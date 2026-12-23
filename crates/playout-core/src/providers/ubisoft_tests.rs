// Port of src/main/providers/ubisoft.test.ts.

use std::path::PathBuf;
use std::sync::Arc;

use playout_shared::defaults::default_settings;
use playout_shared::types::{LaunchSpec, ScannedGame, SourceId};
use serde_json::{json, Value};

use super::types::ScanContext;
use super::ubisoft::{
    build_scanned_game, client_dir_from_key, installs_from_key, merge_installs, ubisoft_provider,
    uplay_uninstall_info, UbisoftInstall, UbisoftUninstallInfo,
};
use crate::logger::create_logger;
use crate::system::registry::RegistryKey;

/// A registry key in its JSON form (what the registry module reads from PowerShell).
fn key_json(name: &str, values: Value, subkeys: Vec<Value>) -> Value {
    json!({
        "name": name,
        "leaf": name.rsplit('\\').next().unwrap_or(name),
        "values": values,
        "subkeys": subkeys
    })
}

fn key(name: &str, values: Value, subkeys: Vec<Value>) -> RegistryKey {
    serde_json::from_value(key_json(name, values, subkeys)).expect("a registry key")
}

fn installs() -> RegistryKey {
    key(
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Ubisoft\\Launcher\\Installs",
        json!({}),
        vec![
            key_json(
                "...\\Installs\\635",
                json!({
                    "InstallDir": "C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/games/Tom Clancy's Rainbow Six Siege/",
                    "Language": "en-US"
                }),
                vec![],
            ),
            key_json(
                "...\\Installs\\5595",
                json!({ "InstallDir": "D:\\Games\\Assassins Creed Valhalla" }),
                vec![],
            ),
            key_json(
                "...\\Installs\\broken",
                json!({ "Language": "en-US" }),
                vec![],
            ),
        ],
    )
}

fn uninstall() -> RegistryKey {
    key(
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        json!({}),
        vec![
            key_json(
                "...\\Uninstall\\Uplay Install 635",
                json!({
                    "DisplayName": "Tom Clancy's Rainbow Six® Siege",
                    "DisplayIcon": "\"C:\\Games\\R6\\RainbowSix.ico\",0",
                    "Publisher": "Ubisoft"
                }),
                vec![],
            ),
            key_json(
                "...\\Uninstall\\Uplay",
                json!({ "DisplayName": "Ubisoft Connect" }),
                vec![],
            ),
            key_json(
                "...\\Uninstall\\Steam App 620",
                json!({ "DisplayName": "Portal 2" }),
                vec![],
            ),
        ],
    )
}

const SIEGE_DIR: &str =
    "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\Tom Clancy's Rainbow Six Siege";

fn install(id: &str, install_dir: &str) -> UbisoftInstall {
    UbisoftInstall {
        id: id.to_string(),
        install_dir: install_dir.to_string(),
    }
}

// describe('registry mapping')

#[test]
fn reads_installs_with_normalized_directories_and_skips_rows_without_installdir() {
    assert_eq!(
        installs_from_key(Some(&installs())),
        vec![
            install("635", SIEGE_DIR),
            install("5595", "D:\\Games\\Assassins Creed Valhalla"),
        ]
    );
    assert_eq!(installs_from_key(None), Vec::new());
}

#[test]
fn indexes_uplay_install_uninstall_rows_by_id() {
    let info = uplay_uninstall_info(Some(&uninstall()));
    assert_eq!(info.keys().collect::<Vec<_>>(), vec!["635"]);
    assert_eq!(
        info.get("635"),
        Some(&UbisoftUninstallInfo {
            display_name: "Tom Clancy's Rainbow Six® Siege".to_string(),
            display_icon: "C:\\Games\\R6\\RainbowSix.ico".to_string(),
        })
    );
    assert_eq!(uplay_uninstall_info(None).len(), 0);
}

#[test]
fn merges_the_32_bit_and_64_bit_trees_first_occurrence_wins() {
    let merged = merge_installs(&[
        vec![install("635", "C:\\A")],
        vec![install("635", "C:\\B"), install("1", "C:\\C")],
    ]);
    assert_eq!(merged, vec![install("635", "C:\\A"), install("1", "C:\\C")]);
}

#[test]
fn reads_the_client_directory() {
    assert_eq!(
        client_dir_from_key(Some(&key(
            "Launcher",
            json!({ "InstallDir": "C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/" }),
            vec![]
        )))
        .as_deref(),
        Some("C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher")
    );
    assert_eq!(
        client_dir_from_key(Some(&key("Launcher", json!({}), vec![]))),
        None
    );
    assert_eq!(client_dir_from_key(None), None);
}

// describe('scanned games')

#[test]
fn builds_the_uplay_launch_uri_and_uses_the_uninstall_title() {
    let installs = installs_from_key(Some(&installs()));
    let info = uplay_uninstall_info(Some(&uninstall()));
    let game = build_scanned_game(
        &installs[0],
        info.get("635"),
        Some("C:\\Games\\R6\\RainbowSix.ico"),
    );
    let expected: ScannedGame = serde_json::from_value(json!({
        "source": "ubisoft",
        "externalId": "635",
        "platformId": "ubisoft",
        "title": "Tom Clancy's Rainbow Six Siege",
        "installDir": SIEGE_DIR,
        "launch": { "kind": "uri", "uri": "uplay://launch/635/0" },
        "tracking": { "mode": "installDir", "installDir": SIEGE_DIR },
        "extra": { "ubisoftId": "635" },
        "localMedia": { "icon": "C:\\Games\\R6\\RainbowSix.ico" }
    }))
    .expect("the expected game");
    assert_eq!(game, expected);
}

#[test]
fn falls_back_to_the_folder_name() {
    let game = build_scanned_game(
        &install("5595", "D:\\Games\\Assassins Creed Valhalla"),
        None,
        None,
    );
    assert_eq!(game.title, "Assassins Creed Valhalla");
    assert_eq!(game.local_media, None);
}

// describe('ubisoft integration (this machine)')

#[tokio::test]
async fn detects_the_client_and_scans_without_throwing() {
    let provider = ubisoft_provider();
    let client = provider.detect_client().await.expect("a detection");
    eprintln!("[ubisoft] client: {client:?}");
    if !client.installed {
        eprintln!("[ubisoft] Ubisoft Connect is not installed on this machine; scan skipped");
        return;
    }
    let games = provider
        .scan_installed(&ScanContext {
            settings: default_settings(),
            log: create_logger("ubisoft-test"),
            resources_dir: PathBuf::from("resources").join("systems"),
            progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
        })
        .await
        .expect("a scan");
    eprintln!(
        "[ubisoft] {} game(s): {}",
        games.len(),
        games
            .iter()
            .map(|g| format!(
                "{} [{}] {}",
                g.title,
                g.external_id,
                g.install_dir.as_deref().unwrap_or("")
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for g in &games {
        assert_eq!(g.source, SourceId::Ubisoft);
        assert_eq!(
            g.launch,
            LaunchSpec::Uri {
                uri: format!("uplay://launch/{}/0", g.external_id)
            }
        );
    }
}
