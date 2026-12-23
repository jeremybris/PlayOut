use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::install_move::{
    install_dir_reg_args, old_default_install_dir, read_install_move, record_install_move,
    should_remember_install_dir, under_program_files, Env, InstallMove,
};

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// readInstallMove / recordInstallMove

#[test]
fn on_the_first_start_rebases_from_the_old_default_folder_once_recorded_from_the_folder_it_ran_from(
) {
    let tmp = tempfile::Builder::new()
        .prefix("install-move-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    let user_data = dir.join("userData");
    let local = dir.join("Local");
    let old = old_default_install_dir(&local);
    let games = dir.join("Games").join("PlayOut");
    assert_eq!(
        read_install_move(&games, &user_data, &local),
        InstallMove {
            moved: true,
            rebase_from: vec![old.clone()]
        }
    );
    record_install_move(&games, &user_data);
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(user_data.join("install-dir.json")).unwrap())
            .unwrap();
    assert_eq!(record, json!({ "exeDir": games.to_string_lossy() }));
    assert!(!read_install_move(&games, &user_data, &local).moved);
    // The user moved the folder: the folder it ran from first.
    let other = dir.join("Other").join("PlayOut");
    assert_eq!(
        read_install_move(&other, &user_data, &local),
        InstallMove {
            moved: true,
            rebase_from: vec![games, old]
        }
    );
}

#[test]
fn names_nothing_when_playout_still_runs_from_the_old_default_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let local = dir.join("Local");
    assert_eq!(
        read_install_move(old_default_install_dir(&local), dir.join("u"), &local).rebase_from,
        Vec::<PathBuf>::new()
    );
}

#[test]
fn reads_an_older_record_that_also_listed_folders_still_to_move() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let user_data = dir.join("userData");
    let games = dir.join("Games").join("PlayOut");
    record_install_move(&games, &user_data);
    std::fs::write(
        user_data.join("install-dir.json"),
        json!({ "exeDir": games.to_string_lossy(), "pending": [dir.join("x").to_string_lossy()] })
            .to_string(),
    )
    .unwrap();
    assert!(!read_install_move(&games, &user_data, dir.join("Local")).moved);
}

// underProgramFiles

#[test]
fn tells_an_install_for_all_users_from_a_per_user_folder() {
    let env = env(&[
        ("ProgramFiles", "C:\\Program Files"),
        ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
    ]);
    let env = Some(&env);
    assert!(under_program_files("C:\\Program Files\\PlayOut", env));
    assert!(under_program_files("c:\\program files (x86)\\PlayOut", env));
    assert!(!under_program_files(
        "C:\\Program Files Extra\\PlayOut",
        env
    ));
    assert!(!under_program_files("C:\\Users\\me\\Games\\PlayOut", env));
    assert!(!under_program_files(
        "C:\\Users\\me\\Games\\PlayOut",
        Some(&Env::new())
    ));
}

// installDirRegArgs

#[test]
fn records_the_folder_in_playouts_own_key_without_a_trailing_backslash() {
    assert_eq!(
        install_dir_reg_args("D:\\My Games\\PlayOut\\"),
        vec![
            "add",
            "HKCU\\Software\\PlayOut",
            "/v",
            "InstallDir",
            "/t",
            "REG_SZ",
            "/d",
            "D:\\My Games\\PlayOut",
            "/f"
        ]
    );
}

// shouldRememberInstallDir

#[test]
fn records_an_installed_copy_its_uninstaller_beside_it_wherever_the_user_moved_it() {
    let env = env(&[("ProgramFiles", "C:\\Program Files")]);
    let has = |p: &Path| p == Path::new("D:\\Games\\PlayOut").join("Uninstall PlayOut.exe");
    assert!(should_remember_install_dir(
        "D:\\Games\\PlayOut",
        Some(&env),
        Some(&has)
    ));
}

#[test]
fn never_records_a_copy_without_the_uninstaller_a_build_folder_a_temporary_folder_or_one_under_program_files(
) {
    let env = env(&[("ProgramFiles", "C:\\Program Files")]);
    assert!(!should_remember_install_dir(
        "C:\\src\\PlayOut\\dist\\win-unpacked",
        Some(&env),
        Some(&|_: &Path| false)
    ));
    assert!(!should_remember_install_dir(
        "C:\\Program Files\\PlayOut",
        Some(&env),
        Some(&|_: &Path| true)
    ));
}
