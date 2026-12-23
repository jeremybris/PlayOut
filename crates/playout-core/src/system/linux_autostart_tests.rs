// Port of src/main/system/linux-autostart.test.ts.

use std::path::Path;

use super::linux_autostart::{
    autostart_entry, autostart_file, autostart_program, is_autostart_enabled, quote_exec_arg,
    set_autostart,
};
use crate::util::install_move::Env;

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// describe('linux autostart')

#[test]
fn lives_in_the_xdg_config_folder() {
    let home = Path::new("/home/me");
    assert_eq!(
        autostart_file(Some(home), Some(&env(&[]))),
        home.join(".config")
            .join("autostart")
            .join("playout.desktop")
    );
    assert_eq!(
        autostart_file(Some(home), Some(&env(&[("XDG_CONFIG_HOME", "/cfg")]))),
        Path::new("/cfg").join("autostart").join("playout.desktop")
    );
}

#[test]
fn starts_the_appimage_file_not_its_temporary_mount() {
    assert_eq!(
        autostart_program(Some(&env(&[(
            "APPIMAGE",
            "/home/me/Apps/PlayOut.AppImage"
        )]))),
        "/home/me/Apps/PlayOut.AppImage"
    );
    assert_eq!(
        autostart_program(Some(&env(&[]))),
        std::env::current_exe()
            .expect("this executable")
            .to_string_lossy()
    );
}

#[test]
fn quotes_a_path_with_spaces_for_the_exec_key() {
    assert_eq!(
        quote_exec_arg("/opt/PlayOut/playout"),
        "/opt/PlayOut/playout"
    );
    assert_eq!(
        quote_exec_arg("/home/me/My Apps/Play$Out"),
        "\"/home/me/My Apps/Play\\$Out\""
    );
    assert!(autostart_entry("/home/me/My Apps/PlayOut.AppImage")
        .contains("Exec=\"/home/me/My Apps/PlayOut.AppImage\" --autostart"));
}

#[tokio::test]
async fn writes_the_entry_reports_it_and_removes_it() {
    let dir = tempfile::Builder::new()
        .prefix("playout-autostart-")
        .tempdir()
        .expect("a temp dir");
    let file = dir.path().join("autostart").join("playout.desktop");
    assert!(!is_autostart_enabled(Some(&file)).await);
    set_autostart(true, Some(&file), Some("/opt/PlayOut/playout"))
        .await
        .expect("the entry is written");
    assert!(is_autostart_enabled(Some(&file)).await);
    assert!(std::fs::read_to_string(&file)
        .expect("the entry")
        .contains("Exec=/opt/PlayOut/playout --autostart"));
    set_autostart(false, Some(&file), None)
        .await
        .expect("the entry is removed");
    assert!(!is_autostart_enabled(Some(&file)).await);
}
