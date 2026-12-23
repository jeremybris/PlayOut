//! The uninstall's cleanup, in folders of its own: what goes, what stays, and that a junction is never followed.

use std::fs;
use std::path::{Path, PathBuf};

use super::system::{admin_script, failed_parts, AdminWork};
use super::*;
use crate::sleep::wake_sources::EMPTY_LEDGER;

struct Pc {
    _dir: tempfile::TempDir,
    root: PathBuf,
    places: Places,
}

impl Pc {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // Brackets, as in the user's own `[Emulators]` folder.
        let root = dir.path().join("[PC]");
        let places = Places {
            install: root.join("Programs").join("PlayOut"),
            user_data: root.join("Roaming").join("playout"),
            local_app_data: root.join("Local"),
            temp: root.join("Temp"),
            pc: "MY-PC".to_string(),
            system: false,
        };
        let pc = Pc {
            _dir: dir,
            root,
            places,
        };
        pc.write("Programs/PlayOut/PlayOut.exe");
        pc.write("Programs/PlayOut/resources/icon.ico");
        pc
    }

    fn at(&self, path: &str) -> PathBuf {
        path.split('/').fold(self.root.clone(), |p, s| p.join(s))
    }

    fn write(&self, path: &str) {
        self.write_text(path, "x");
    }

    fn write_text(&self, path: &str, text: &str) {
        let file = self.at(path);
        fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        fs::write(file, text).expect("file");
    }

    fn settings(&self, emulation: &Path, roms: Option<&Path>) {
        let value = serde_json::json!({"library": {"emulationDir": emulation, "romsRoot": roms}});
        self.write_text("Roaming/playout/settings.json", &value.to_string());
    }

    fn has(&self, path: &str) -> bool {
        fs::symlink_metadata(self.at(path)).is_ok()
    }

    #[cfg(windows)]
    fn junction(&self, link: &str, target: &str) {
        let link = self.at(link);
        fs::create_dir_all(link.parent().expect("parent")).expect("folder");
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(self.at(target))
            .output()
            .expect("mklink");
        assert!(made.status.success(), "{made:?}");
    }

    async fn clean(&self, personal: bool) {
        let notes = clean_up(&self.places, personal).await;
        assert_eq!(notes, Vec::<String>::new());
    }
}

fn full_pc() -> Pc {
    let pc = Pc::new();
    pc.settings(&pc.at("Documents/Emulation"), None);
    for file in [
        "Programs/PlayOut/Emulators/Dolphin/Dolphin.exe",
        "Programs/PlayOut/Recompilations/.playout/recomps.json",
        "Programs/PlayOut/Recompilations/Game/save.bin",
        "Programs/PlayOut/VR Mods/a.zip",
        "Programs/PlayOut/Upgrades/b.dll",
        "Programs/PlayOut/Other/c.txt",
        "Roaming/playout/Emulators/Old/old.exe",
        "Roaming/playout/library.json",
        "Roaming/playout/library.json.bak.1",
        "Roaming/playout/Local State",
        "Roaming/playout/accounts.json",
        "Roaming/playout/media/cover.png",
        "Roaming/playout/pc-save-backups/1/save",
        "Roaming/playout/logs/main.log",
        "Roaming/playout/Cache/f",
        "Roaming/playout/streaming/media-cache/f",
        "Roaming/playout/streaming/hosts.json",
        "Roaming/playout/PeerParty/PeerParty.exe",
        "Roaming/playout/PeerParty/peerparty-data/hooks/h.dll",
        "Roaming/playout/PeerParty/peerparty-data/players.json",
        "Local/playout-updater/pending/setup.exe",
        "Local/PlayOut/icon-extract/i.png",
        "Local/Other/keep.txt",
        "Temp/playout-galaxy-hidden-copy-1/galaxy.db",
        "Temp/other.txt",
        "Documents/Emulation/roms/snes/game.sfc",
        "Documents/Emulation/saves/s.srm",
        "Documents/Emulation/PlayOut/Favorites/OTHER-PC.json",
    ] {
        pc.write(file);
    }
    pc.write(&format!(
        "Documents/Emulation/PlayOut/Favorites/{}",
        pc_file_name("MY-PC")
    ));
    pc
}

const GONE_ALWAYS: &[&str] = &[
    "Programs/PlayOut/Emulators",
    "Programs/PlayOut/Recompilations",
    "Programs/PlayOut/VR Mods",
    "Programs/PlayOut/Upgrades",
    "Roaming/playout/Emulators",
    "Roaming/playout/logs",
    "Roaming/playout/Cache",
    "Roaming/playout/streaming/media-cache",
    "Roaming/playout/PeerParty/PeerParty.exe",
    "Roaming/playout/PeerParty/peerparty-data/hooks",
    "Local/playout-updater",
    "Local/PlayOut",
    "Temp/playout-galaxy-hidden-copy-1",
];

const NEVER_GONE: &[&str] = &[
    // Not a folder PlayOut makes.
    "Programs/PlayOut/Other/c.txt",
    "Local/Other/keep.txt",
    "Temp/other.txt",
    "Documents/Emulation/roms/snes/game.sfc",
    "Documents/Emulation/saves/s.srm",
    "Documents/Emulation/PlayOut/Favorites/OTHER-PC.json",
];

#[tokio::test]
async fn keeps_personal_data_when_it_was_not_ticked() {
    let pc = full_pc();
    pc.clean(false).await;
    for path in GONE_ALWAYS {
        assert!(!pc.has(path), "{path} is still there");
    }
    for path in NEVER_GONE {
        assert!(pc.has(path), "{path} is gone");
    }
    for path in [
        "library.json",
        "library.json.bak.1",
        "settings.json",
        "Local State",
        "accounts.json",
        "media/cover.png",
        "pc-save-backups/1/save",
        "streaming/hosts.json",
        "PeerParty/peerparty-data/players.json",
    ] {
        assert!(pc.has(&format!("Roaming/playout/{path}")), "{path} is gone");
    }
    assert!(pc.has(&format!(
        "Documents/Emulation/PlayOut/Favorites/{}",
        pc_file_name("MY-PC")
    )));
}

#[tokio::test]
async fn deletes_personal_data_when_it_was_ticked() {
    let pc = full_pc();
    pc.clean(true).await;
    for path in GONE_ALWAYS {
        assert!(!pc.has(path), "{path} is still there");
    }
    for path in NEVER_GONE {
        assert!(pc.has(path), "{path} is gone");
    }
    assert!(!pc.has("Roaming/playout"));
    assert!(!pc.has(&format!(
        "Documents/Emulation/PlayOut/Favorites/{}",
        pc_file_name("MY-PC")
    )));
    // The program itself is the uninstaller's.
    assert!(pc.has("Programs/PlayOut/PlayOut.exe"));
    assert!(pc.has("Programs/PlayOut/resources/icon.ico"));
}

#[cfg(windows)]
#[tokio::test]
async fn removes_a_junction_and_nothing_it_leads_to() {
    let pc = full_pc();
    pc.junction(
        "Programs/PlayOut/Emulators/Model2/roms",
        "Documents/Emulation/roms",
    );
    pc.junction(
        "Programs/PlayOut/Emulators/Dolphin/User/GC",
        "Documents/Emulation/saves",
    );
    // One that leads nowhere any more.
    pc.write("gone/f");
    pc.junction("Programs/PlayOut/Emulators/Dolphin/Old", "gone");
    fs::remove_dir_all(pc.at("gone")).expect("removed");
    // The data folder's own Emulators as a link.
    pc.write("Elsewhere/mine.txt");
    pc.junction("Roaming/playout/VR Mods", "Elsewhere");
    pc.clean(true).await;
    assert!(!pc.has("Programs/PlayOut/Emulators"));
    assert!(!pc.has("Roaming/playout"));
    assert!(pc.has("Elsewhere/mine.txt"));
    for path in NEVER_GONE {
        assert!(pc.has(path), "{path} is gone");
    }
}

#[tokio::test]
async fn keeps_real_emulation_and_roms_folders_at_any_depth() {
    let pc = full_pc();
    for file in [
        "Programs/PlayOut/Emulation/saves/a",
        "Programs/PlayOut/ROMS/b",
        "Programs/PlayOut/Emulators/MAME/roms/pac.zip",
        "Programs/PlayOut/Emulators/MAME/mame.exe",
        // What an emulator ships there is not the user's.
        "Programs/PlayOut/Emulators/FBNeo/roms/dir.txt",
        "Roaming/playout/Emulation/roms/c",
    ] {
        pc.write(file);
    }
    pc.clean(true).await;
    assert!(pc.has("Programs/PlayOut/Emulation/saves/a"));
    assert!(pc.has("Programs/PlayOut/ROMS/b"));
    assert!(pc.has("Programs/PlayOut/Emulators/MAME/roms/pac.zip"));
    assert!(!pc.has("Programs/PlayOut/Emulators/MAME/mame.exe"));
    assert!(!pc.has("Programs/PlayOut/Emulators/FBNeo"));
    assert!(pc.has("Roaming/playout/Emulation/roms/c"));
    assert!(!pc.has("Roaming/playout/library.json"));
}

#[tokio::test]
async fn keeps_the_folders_the_settings_name_whatever_they_are_called() {
    let pc = full_pc();
    pc.settings(
        &pc.at("Programs/PlayOut/Upgrades/My Stuff"),
        Some(&pc.at("Programs/PlayOut/Games")),
    );
    pc.write("Programs/PlayOut/Upgrades/My Stuff/a");
    pc.write("Programs/PlayOut/Games/b");
    pc.clean(true).await;
    assert!(pc.has("Programs/PlayOut/Upgrades/My Stuff/a"));
    assert!(!pc.has("Programs/PlayOut/Upgrades/b.dll"));
    assert!(pc.has("Programs/PlayOut/Games/b"));
}

#[tokio::test]
async fn reads_the_folder_from_a_backup_when_the_settings_are_damaged() {
    let pc = full_pc();
    let named = pc.at("Programs/PlayOut/Mine");
    pc.settings(&named, None);
    fs::rename(
        pc.at("Roaming/playout/settings.json"),
        pc.at("Roaming/playout/settings.json.bak"),
    )
    .expect("renamed");
    // What PlayOut does with a damaged file: its copy is as damaged.
    let cut = fs::read_to_string(pc.at("Roaming/playout/settings.json.bak")).expect("read");
    pc.write_text(
        "Roaming/playout/settings.json.bak",
        cut.trim_end_matches('}'),
    );
    pc.write_text("Roaming/playout/settings.json", "{}");
    pc.write("Programs/PlayOut/Mine/a");
    pc.clean(true).await;
    assert!(pc.has("Programs/PlayOut/Mine/a"));
}

#[tokio::test]
async fn an_emulation_folder_that_holds_playout_loses_only_what_is_playouts() {
    let pc = full_pc();
    // The Emulation folder is the folder PlayOut was put into, and the data folder lies in it too.
    pc.settings(&pc.root.clone(), None);
    pc.write("Programs/PlayOut/Mine/a");
    pc.write("Roaming/playout/unknown/b");
    pc.write("Roaming/playout/unknown.json");
    pc.clean(true).await;
    assert!(!pc.has("Programs/PlayOut/Emulators"));
    assert!(pc.has("Programs/PlayOut/Mine/a"));
    assert!(pc.has("Roaming/playout/unknown/b"));
    assert!(pc.has("Roaming/playout/unknown.json"));
    for gone in ["library.json", "library.json.bak.1", "media", "logs"] {
        assert!(!pc.has(&format!("Roaming/playout/{gone}")), "{gone}");
    }
    for path in NEVER_GONE {
        assert!(pc.has(path), "{path} is gone");
    }
}

#[tokio::test]
async fn an_unfinished_move_keeps_its_record_and_its_folders() {
    let pc = full_pc();
    let from = pc.at("Programs/PlayOut/Upgrades/From");
    pc.write("Programs/PlayOut/Upgrades/From/a");
    pc.write_text(
        "Roaming/playout/emulation-move.json",
        &serde_json::json!({"phase": "copying", "from": from}).to_string(),
    );
    pc.clean(true).await;
    assert!(pc.has("Programs/PlayOut/Upgrades/From/a"));
    assert!(pc.has("Roaming/playout/emulation-move.json"));
    assert!(!pc.has("Roaming/playout/library.json"));
}

#[tokio::test]
async fn an_unfinished_import_keeps_the_recompilations_and_says_so() {
    let pc = full_pc();
    pc.write("Programs/PlayOut/Recompilations/.playout/import-journal.json");
    let notes = clean_up(&pc.places, true).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("Recompilations"));
    assert!(pc.has("Programs/PlayOut/Recompilations/Game/save.bin"));
    assert!(!pc.has("Programs/PlayOut/Emulators"));
}

#[cfg(windows)]
#[tokio::test]
async fn deletes_read_only_files_and_names_what_is_in_use() {
    use std::os::windows::fs::OpenOptionsExt;
    let pc = full_pc();
    let file = pc.at("Programs/PlayOut/Emulators/Dolphin/Dolphin.exe");
    let mut permissions = fs::metadata(&file).expect("there").permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions).expect("set");
    // Shared with nobody.
    let _held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(pc.at("Programs/PlayOut/Upgrades/b.dll"))
        .expect("open");
    let notes = clean_up(&pc.places, false).await;
    assert!(!pc.has("Programs/PlayOut/Emulators"));
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("b.dll"));
}

#[test]
fn a_guard_compares_whole_folder_names() {
    let guard = Guard::new(&[PathBuf::from("/x/Emu")], &[Path::new("/x/Emu2")]);
    assert!(!guard.is_dropped(Path::new("/x/Emu2")));
    assert!(Guard::new(&[PathBuf::from("/x")], &[Path::new("/x/Emu2")])
        .is_dropped(Path::new("/x/Emu2")));
}

#[test]
fn only_the_uninstaller_may_ask() {
    assert!(has_cleanup_flag(&["a".into(), CLEANUP_FLAG.into()]));
    assert!(!has_cleanup_flag(&["a".into(), PERSONAL_FLAG.into()]));
}

// installer-rust.nsh and this module name the same switches, variable and answers.
#[test]
fn the_uninstaller_uses_these_switches() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../xtask/assets/build/installer-rust.nsh");
    let script = fs::read_to_string(path).expect("installer-rust.nsh");
    for wanted in [
        CLEANUP_FLAG.to_string(),
        CHECK_FLAG.to_string(),
        PERSONAL_FLAG.to_string(),
        QUIET_FLAG.to_string(),
        COPY_FLAG.to_string(),
        format!("{LANGUAGE_SWITCH}es"),
        format!("t \"{CONFIRM_ENV}\", t \"1\""),
        format!("$R0 != {}", exit::RUNNING),
        format!("$R0 != {}", exit::LEFTOVERS),
    ] {
        assert!(script.contains(&wanted), "{wanted}");
    }
}

#[test]
fn reads_which_part_of_the_administrator_step_failed() {
    assert_eq!(failed_parts(Some(0)), 0);
    assert_eq!(failed_parts(Some(64 + 5)), 5);
    // Declined; never ran; PowerShell's own.
    for code in [Some(1223), None, Some(1)] {
        assert_eq!(failed_parts(code), 15);
    }
}

#[cfg(windows)]
#[tokio::test]
async fn the_administrator_script_is_valid_and_fits_a_command_line() {
    use crate::emulator_setup::run::{compressed_power_shell_args, run_process, RunOptions};
    use crate::system::powershell::ps_quote;
    let mut sleep = EMPTY_LEDGER;
    sleep.devices = (0..20).map(|n| format!("Device ‘{n}’ (it's)")).collect();
    sleep.hibernation = true;
    let work = AdminWork {
        sleep: Some(sleep),
        controller_wake: vec!["HID\\VID_045E&PID_0B12\\7&1".to_string()],
        helper: true,
        forget_rtss: true,
        firewall: vec![PathBuf::from("C:\\It's [mine]\\PlayOut")],
    };
    let script = admin_script(&work);
    assert!(script.starts_with(crate::performance::helper::script::PS_MODULE_PATH_RESET));
    let length: usize = compressed_power_shell_args(&script)
        .iter()
        .map(|a| a.len() + 3)
        .sum();
    assert!(length < 30_000, "{length}");
    let roots = [PathBuf::from("C:\\It's [mine]\\PlayOut")];
    for script in [
        script,
        super::system::end_script(&roots),
        super::system::registry_script(&roots, true),
        super::system::registry_script(&roots, false),
    ] {
        // Only read, never run.
        let check = format!(
            "$e=$null;[void][Management.Automation.Language.Parser]::ParseInput({},[ref]$null,[ref]$e);\"errors: $($e.Count) $($e|Out-String)\"",
            ps_quote(&script)
        );
        let result = run_process(
            "powershell.exe",
            &compressed_power_shell_args(&check),
            Some(RunOptions {
                timeout_ms: Some(60_000),
                ..Default::default()
            }),
        )
        .await
        .expect("powershell");
        assert!(result.stdout.starts_with("errors: 0"), "{}", result.stdout);
    }
}

#[tokio::test]
async fn unreadable_settings_leave_what_is_not_known() {
    let pc = full_pc();
    pc.write_text("Roaming/playout/settings.json", "\u{0}\u{0}");
    pc.write("Roaming/playout/Mine/bios.bin");
    pc.clean(true).await;
    assert!(pc.has("Roaming/playout/Mine/bios.bin"));
    assert!(!pc.has("Roaming/playout/library.json"));
}

#[cfg(windows)]
#[tokio::test]
async fn protects_an_emulation_folder_reached_through_a_link() {
    let mut pc = full_pc();
    // PlayOut was moved, with a junction left at the old place, which is the one that is registered.
    pc.junction("Old place", "Programs/PlayOut");
    pc.places.install = pc.at("Old place");
    pc.settings(&pc.at("Programs/PlayOut/Upgrades/Mine"), None);
    pc.write("Programs/PlayOut/Upgrades/Mine/bios.bin");
    pc.clean(true).await;
    assert!(pc.has("Programs/PlayOut/Upgrades/Mine/bios.bin"));
    assert!(!pc.has("Programs/PlayOut/Upgrades/b.dll"));
    assert!(!pc.has("Programs/PlayOut/Emulators"));
}

#[tokio::test]
async fn an_old_copy_takes_only_its_own_folders() {
    let pc = full_pc();
    let notes = clean_up_copy(&pc.places).await;
    assert_eq!(notes, Vec::<String>::new());
    assert!(!pc.has("Programs/PlayOut/Emulators"));
    for kept in [
        "library.json",
        "logs/main.log",
        "Emulators/Old/old.exe",
        "Cache/f",
    ] {
        assert!(pc.has(&format!("Roaming/playout/{kept}")), "{kept}");
    }
    assert!(pc.has("Local/playout-updater/pending/setup.exe"));
    for path in NEVER_GONE {
        assert!(pc.has(path), "{path} is gone");
    }
}

#[tokio::test]
async fn puts_a_held_disc_image_back_and_keeps_the_record_of_one_it_cannot() {
    let pc = full_pc();
    let id = "hold-123456";
    let entry = |dir: &Path, name: &str| {
        serde_json::json!({
            "original": dir.join(name),
            "held": dir.join(".playout-held").join(id).join(name),
        })
    };
    let roms = pc.at("Documents/Emulation/roms/gc");
    let away = pc.at("Not connected");
    let manifest = |entries: Vec<Value>| {
        serde_json::json!({"version": 1, "installed": {}, "heldImages": {id: {
            "recompId": "x", "gameId": "rom:gc:a", "state": "testing", "entries": entries}}})
        .to_string()
    };
    pc.write(&format!(
        "Documents/Emulation/roms/gc/.playout-held/{id}/a.iso"
    ));
    pc.write_text(
        "Programs/PlayOut/Recompilations/.playout/recomps.json",
        &manifest(vec![entry(&roms, "a.iso")]),
    );
    pc.write_text(
        "Roaming/playout/Recompilations/.playout/recomps.json",
        &manifest(vec![entry(&away, "b.iso")]),
    );
    let read = parse_recomp_manifest(&manifest(vec![entry(&roms, "a.iso")])).expect("manifest");
    assert_eq!(
        read.held_images.len(),
        1,
        "the test's record is a valid one"
    );
    let notes = clean_up(&pc.places, true).await;
    assert!(pc.has("Documents/Emulation/roms/gc/a.iso"));
    assert!(!pc.has("Programs/PlayOut/Recompilations"));
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("b.iso"));
    assert!(pc.has("Roaming/playout/Recompilations/.playout/recomps.json"));
}

#[test]
fn finds_the_games_folders() {
    let dir = if cfg!(windows) {
        "D:\\Games\\X"
    } else {
        "/games/x"
    };
    let library = serde_json::json!({"games": {
        "a": {"install": {"installDir": dir}},
        "b": {"tracking": {"mode": "installDir", "installDir": dir}},
        "c": {"installDir": "relative"},
    }});
    assert_eq!(super::system::install_dirs(&library), [PathBuf::from(dir)]);
}

// Read only: who is signed in and what there is.
#[cfg(windows)]
#[tokio::test]
async fn the_probe_answers() {
    let roots = [PathBuf::from("C:\\Nobody's [folder]")];
    let answer = super::system::power_shell_json(&super::system::probe_script(&roots))
        .await
        .expect("an answer");
    assert!(answer["sid"]
        .as_str()
        .is_some_and(|sid| sid.starts_with("S-1-")));
    assert!(answer["helper"].is_boolean() && answer["rtss"].is_boolean());
    assert!(answer["firewall"].is_i64());
    assert_eq!(answer["other"], Value::Null, "{answer}");
}

#[tokio::test]
async fn an_old_copy_keeps_an_unfinished_import_too() {
    let pc = full_pc();
    pc.write("Programs/PlayOut/Recompilations/.playout/import-journal.json");
    let notes = clean_up_copy(&pc.places).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(pc.has("Programs/PlayOut/Recompilations/Game/save.bin"));
    assert!(!pc.has("Programs/PlayOut/Emulators"));
}
