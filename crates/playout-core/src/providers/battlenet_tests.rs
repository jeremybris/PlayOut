//! Port of `src/main/providers/battlenet.test.ts`.
#![cfg_attr(not(windows), allow(unused_imports, dead_code))]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prost::Message;
use serde_json::{json, Value};

use playout_shared::defaults::default_settings;
use playout_shared::types::{LaunchSpec, SourceId, TrackingSpec};

use crate::logger::{create_logger, Logger};

use super::battlenet::{
    battlenet_provider, build_scanned_game, client_dir_from_uninstall_entries,
    detect_from_product_db, detect_from_uninstall_entries, find_product_by_uid, load_product_table,
    parse_product_db, proto, BattlenetProduct, BattlenetProductType, DetectedProduct, DetectedVia,
    ProductInstall, UninstallEntry,
};
use super::types::ScanContext;

fn resources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
}

fn log() -> Logger {
    Logger::silent()
}

/// An Uninstall entry with the given fields over the test's defaults (`entry({ ... })`).
fn entry(partial: Value) -> UninstallEntry {
    let mut full = json!({
        "keyName": "key",
        "hive": "HKLM",
        "view": "x86",
        "displayName": "",
        "installLocation": "",
        "uninstallString": "",
        "publisher": "",
        "displayIcon": "",
        "displayVersion": ""
    });
    if let (Some(full), Some(partial)) = (full.as_object_mut(), partial.as_object()) {
        for (key, value) in partial {
            full.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(full).expect("an uninstall entry")
}

fn product(
    code: &str,
    uid: &str,
    name: &str,
    type_: BattlenetProductType,
    classic_executable: Option<&str>,
    executables: Option<&[&str]>,
    process_names: Option<&[&str]>,
) -> BattlenetProduct {
    let list = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    BattlenetProduct {
        code: code.to_string(),
        uid: uid.to_string(),
        name: name.to_string(),
        type_,
        classic_executable: classic_executable.map(str::to_string),
        install_folder: None,
        executables: executables.map(list),
        process_names: process_names.map(list),
    }
}

fn table() -> Vec<BattlenetProduct> {
    use BattlenetProductType::{Classic, Default};
    vec![
        product(
            "WoW",
            "wow",
            "World of Warcraft",
            Default,
            None,
            Some(&["_retail_\\Wow.exe"]),
            Some(&["Wow", "WowClassic"]),
        ),
        product(
            "Pro",
            "prometheus",
            "Overwatch 2",
            Default,
            None,
            None,
            Some(&["Overwatch"]),
        ),
        product(
            "D2",
            "Diablo II",
            "Diablo II",
            Classic,
            Some("Diablo II.exe"),
            None,
            Some(&["Diablo II", "Game"]),
        ),
        product(
            "D2X",
            "Diablo II",
            "Diablo II: Lord of Destruction",
            Classic,
            Some("Diablo II.exe"),
            None,
            Some(&["Diablo II", "Game"]),
        ),
        product(
            "W1R",
            "w1r",
            "Warcraft: Remastered",
            Default,
            None,
            None,
            Some(&[]),
        ),
        product(
            "W1",
            "w1",
            "Warcraft: Orcs & Humans",
            Default,
            None,
            None,
            None,
        ),
    ]
}

// --- product.db parsing ---------------------------------------------------------------------------------------

#[test]
fn decodes_product_installs_from_a_protobuf_fixture() {
    let fixture = proto::ProductDb {
        product_installs: vec![
            proto::ProductInstall {
                uid: "wow".into(),
                product_code: "WoW".into(),
                settings: Some(proto::UserSettings {
                    install_path: "C:/Program Files (x86)/World of Warcraft/".into(),
                    ..Default::default()
                }),
                cached_product_state: Some(proto::CachedProductState {
                    base_product_state: Some(proto::BaseProductState {
                        installed: Some(true),
                        playable: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            proto::ProductInstall {
                uid: "battle.net".into(),
                product_code: "bna".into(),
                settings: Some(proto::UserSettings {
                    install_path: "C:/Program Files (x86)/Battle.net".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            proto::ProductInstall {
                uid: "agent".into(),
                product_code: "agent".into(),
                ..Default::default()
            },
        ],
        active_processes: vec![proto::ActiveProcess {
            process_name: "Agent.exe".into(),
            pid: 1234,
            uri: vec!["x".into()],
        }],
        product_configs: vec![proto::ProductConfig {
            product_code: "WoW".into(),
            metadata_hash: "abc".into(),
            timestamp: "1".into(),
        }],
        download_settings: Some(proto::DownloadSettings {
            download_limit: 0,
            backfill_limit: 0,
        }),
        ..Default::default()
    }
    .encode_to_vec();
    let installs = parse_product_db(&fixture).expect("a product.db");
    assert_eq!(
        installs,
        vec![
            ProductInstall {
                uid: "wow".into(),
                product_code: "WoW".into(),
                install_path: "C:\\Program Files (x86)\\World of Warcraft".into(),
                installed: Some(true),
                playable: Some(true),
            },
            ProductInstall {
                uid: "battle.net".into(),
                product_code: "bna".into(),
                install_path: "C:\\Program Files (x86)\\Battle.net".into(),
                installed: None,
                playable: None,
            },
            ProductInstall {
                uid: "agent".into(),
                product_code: "agent".into(),
                install_path: String::new(),
                installed: None,
                playable: None,
            },
        ]
    );
}

#[test]
fn throws_on_garbage_so_the_caller_can_log_and_skip() {
    assert!(parse_product_db(&[0x0a, 0xff, 0xff, 0xff, 0xff]).is_err());
}

/// protobufjs reads a string field whatever its bytes: one that is not UTF-8 does not cost the whole file.
#[test]
fn a_text_field_that_is_not_utf_8_does_not_cost_the_other_installs() {
    let fixture = proto::ProductDb {
        product_installs: vec![
            proto::ProductInstall {
                uid: "wow".into(),
                product_code: "WoW".into(),
                settings: Some(proto::UserSettings {
                    install_path: "C:/Games/WoW".into(),
                    ..Default::default()
                }),
                cached_product_state: Some(proto::CachedProductState {
                    base_product_state: Some(proto::BaseProductState {
                        installed: Some(true),
                        decryption_key: vec![0xff, 0xfe],
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            proto::ProductInstall {
                uid: "prometheus".into(),
                product_code: vec![b'P', 0xff],
                ..Default::default()
            },
        ],
        ..Default::default()
    }
    .encode_to_vec();
    let installs = parse_product_db(&fixture).expect("a product.db");
    assert_eq!(installs.len(), 2);
    assert_eq!(installs[0].install_path, "C:\\Games\\WoW");
    assert_eq!(installs[0].installed, Some(true));
    assert_eq!(installs[1].uid, "prometheus");
    assert_eq!(installs[1].product_code, "P\u{FFFD}");
}

// --- product table --------------------------------------------------------------------------------------------

#[tokio::test]
async fn loads_resources_systems_battlenet_products_json() {
    let products = load_product_table(resources(), Some(&log())).await;
    assert_eq!(products.len(), 35);
    assert_eq!(
        products
            .iter()
            .map(|p| &p.code)
            .collect::<HashSet<_>>()
            .len(),
        35
    );
    for p in &products {
        assert!(!p.name.is_empty());
        if p.type_ == BattlenetProductType::Classic {
            assert!(p
                .classic_executable
                .as_deref()
                .is_some_and(|exe| exe.ends_with(".exe")));
        }
        assert!(p.process_names.is_some());
    }
    assert!(products
        .iter()
        .find(|p| p.code == "WoW")
        .and_then(|p| p.process_names.as_ref())
        .is_some_and(|names| names.iter().any(|n| n == "Wow")));
    assert_eq!(
        products
            .iter()
            .find(|p| p.code == "Pro")
            .map(|p| p.uid.as_str()),
        Some("prometheus")
    );
}

#[tokio::test]
async fn returns_an_empty_list_for_a_missing_table() {
    assert_eq!(
        load_product_table(crate::util::paths::resolve("does-not-exist"), Some(&log())).await,
        Vec::new()
    );
}

// --- uid matching ---------------------------------------------------------------------------------------------

#[test]
fn matches_exactly_then_by_prefix_and_keeps_w1_w1r_apart() {
    let table = table();
    let code = |uid: &str| find_product_by_uid(&table, uid).map(|p| p.code.as_str());
    assert_eq!(code("wow_enus"), Some("WoW"));
    assert_eq!(code("WOW"), Some("WoW"));
    assert_eq!(code("w1r"), Some("W1R"));
    assert_eq!(code("w1"), Some("W1"));
    assert_eq!(code("pro_beta"), None);
    assert_eq!(code("battle.net"), None);
    assert_eq!(code("Diablo II"), None);
}

// --- registry detection ---------------------------------------------------------------------------------------

fn entries() -> Vec<UninstallEntry> {
    vec![
        entry(json!({
            "keyName": "World of Warcraft",
            "displayName": "World of Warcraft",
            "installLocation": "C:\\Games\\World of Warcraft\\",
            "uninstallString": "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --lang=enUS --uid=wow_enus --displayname=\"World of Warcraft\""
        })),
        entry(json!({
            "keyName": "World of Warcraft Beta",
            "displayName": "World of Warcraft Beta",
            "installLocation": "C:\\Games\\World of Warcraft Beta\\",
            "uninstallString": "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --lang=enUS --uid=wow_beta --displayname=\"World of Warcraft Beta\""
        })),
        entry(json!({
            "keyName": "Overwatch",
            "displayName": "Overwatch",
            "installLocation": "C:\\Games\\Overwatch\\",
            "uninstallString": "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --lang=enUS --uid=prometheus --displayname=\"Overwatch\""
        })),
        entry(json!({
            "keyName": "Diablo II",
            "displayName": "Diablo II",
            "publisher": "Blizzard Entertainment",
            "installLocation": "C:\\Games\\Diablo II",
            "uninstallString": "C:\\Games\\Diablo II\\Unins.exe"
        })),
        entry(json!({
            "keyName": "Battle.net",
            "displayName": "Battle.net",
            "installLocation": "C:\\Program Files (x86)\\Battle.net",
            "uninstallString": "\"C:\\Program Files (x86)\\Battle.net\\Battle.net.exe\" --uninstall -uid=battle.net"
        })),
    ]
}

fn exists(p: &str) -> bool {
    [
        "c:\\games\\world of warcraft",
        "c:\\games\\diablo ii\\diablo ii.exe",
        "c:\\games\\world of warcraft beta",
    ]
    .contains(&p.to_lowercase().as_str())
}

// The classic rows join the install folder and the executable with the platform's separator, as Node's `join` did:
// the expectations are Windows paths.
#[cfg(windows)]
#[test]
fn maps_uninstall_strings_to_products_skips_betas_and_missing_folders_finds_classic_games() {
    let found = detect_from_uninstall_entries(&entries(), &table(), exists);
    assert_eq!(
        found
            .iter()
            .map(|d| (d.product.code.as_str(), d.install_dir.as_str(), d.via))
            .collect::<Vec<_>>(),
        vec![
            ("WoW", "C:\\Games\\World of Warcraft", DetectedVia::Registry),
            ("D2", "C:\\Games\\Diablo II", DetectedVia::Classic),
            ("D2X", "C:\\Games\\Diablo II", DetectedVia::Classic),
        ]
    );
    assert_eq!(found[0].uid.as_deref(), Some("wow_enus"));
}

#[test]
fn adds_product_db_rows_the_registry_did_not_list() {
    let already = detect_from_uninstall_entries(&entries(), &table(), exists);
    let install = |uid: &str, product_code: &str, install_path: &str| ProductInstall {
        uid: uid.into(),
        product_code: product_code.into(),
        install_path: install_path.into(),
        installed: None,
        playable: None,
    };
    let installs = vec![
        install("wow", "WoW", "C:\\Games\\World of Warcraft"),
        install("prometheus", "Pro", "C:\\Games\\Overwatch"),
        install("battle.net", "bna", "C:\\Program Files (x86)\\Battle.net"),
        install("wow_ptr", "WoWT", "C:\\Games\\World of Warcraft Beta"),
    ];
    let found = detect_from_product_db(&installs, &table(), &already, |p| {
        exists(p) || p.to_lowercase() == "c:\\games\\overwatch"
    });
    assert_eq!(
        found
            .iter()
            .map(|d| (d.product.code.as_str(), d.via))
            .collect::<Vec<_>>(),
        vec![("Pro", DetectedVia::ProductDb)]
    );
}

#[test]
fn finds_the_client_directory() {
    assert_eq!(
        client_dir_from_uninstall_entries(&entries()).as_deref(),
        Some("C:\\Program Files (x86)\\Battle.net")
    );
    assert_eq!(client_dir_from_uninstall_entries(&[]), None);
}

// --- scanned games --------------------------------------------------------------------------------------------

const CLIENT: &str = "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe";

#[cfg(windows)]
#[test]
fn launches_default_products_through_the_client_and_tracks_by_process_names() {
    let game = build_scanned_game(
        &DetectedProduct {
            product: table()[0].clone(),
            install_dir: "C:\\Games\\World of Warcraft".into(),
            uid: Some("wow_enus".into()),
            via: DetectedVia::Registry,
        },
        Some(CLIENT),
        Some("C:\\Games\\World of Warcraft\\_retail_\\Wow.exe"),
    );
    assert_eq!(game.external_id, "WoW");
    assert_eq!(
        game.launch,
        LaunchSpec::Exec {
            file: CLIENT.into(),
            args: vec!["--exec=launch WoW".into()],
            cwd: Some("C:\\Program Files (x86)\\Battle.net".into()),
        }
    );
    assert_eq!(
        game.tracking,
        TrackingSpec::Process {
            process_names: vec!["Wow".into(), "WowClassic".into()]
        }
    );
    assert_eq!(
        game.exe_path.as_deref(),
        Some("C:\\Games\\World of Warcraft\\_retail_\\Wow.exe")
    );
    let extra = game.extra.expect("extra");
    assert_eq!(extra.get("productCode"), Some(&json!("WoW")));
    assert_eq!(extra.get("uid"), Some(&json!("wow_enus")));
    assert_eq!(extra.get("installedVia"), Some(&json!("registry")));
    assert_eq!(extra.get("launchesViaClient"), Some(&json!(true)));
    assert_eq!(extra.get("clientPath"), Some(&json!(CLIENT)));
}

#[test]
fn falls_back_to_install_directory_tracking_without_process_names() {
    let game = build_scanned_game(
        &DetectedProduct {
            product: table()[5].clone(),
            install_dir: "C:\\Games\\Warcraft I".into(),
            uid: None,
            via: DetectedVia::ProductDb,
        },
        Some(CLIENT),
        None,
    );
    assert_eq!(
        game.tracking,
        TrackingSpec::InstallDir {
            install_dir: "C:\\Games\\Warcraft I".into()
        }
    );
}

#[cfg(windows)]
#[test]
fn runs_classic_games_directly() {
    let game = build_scanned_game(
        &DetectedProduct {
            product: table()[3].clone(),
            install_dir: "C:\\Games\\Diablo II".into(),
            uid: None,
            via: DetectedVia::Classic,
        },
        Some(CLIENT),
        None,
    );
    assert_eq!(
        game.launch,
        LaunchSpec::Exec {
            file: "C:\\Games\\Diablo II\\Diablo II.exe".into(),
            args: vec![],
            cwd: Some("C:\\Games\\Diablo II".into()),
        }
    );
    assert_eq!(game.title, "Diablo II: Lord of Destruction");
    assert_eq!(
        game.tracking,
        TrackingSpec::Process {
            process_names: vec!["Diablo II".into(), "Game".into()]
        }
    );
}

// --- battlenet integration (this machine) ---------------------------------------------------------------------

#[tokio::test]
async fn detects_the_client_and_scans_without_throwing() {
    let provider = battlenet_provider();
    let client = provider.detect_client().await.expect("a client answer");
    println!(
        "[battlenet] client: {}",
        serde_json::to_string(&client).unwrap_or_default()
    );
    if !client.installed {
        println!("[battlenet] Battle.net is not installed on this machine; scan skipped");
        return;
    }
    let games = provider
        .scan_installed(&ScanContext {
            settings: default_settings(),
            log: create_logger("battlenet-test"),
            resources_dir: resources(),
            progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
        })
        .await
        .expect("a scan");
    println!(
        "[battlenet] {} game(s): {}",
        games.len(),
        games
            .iter()
            .map(|g| format!(
                "{} [{}] {}",
                g.title,
                g.external_id,
                g.install_dir.as_deref().unwrap_or_default()
            ))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for g in &games {
        assert_eq!(g.source, SourceId::Battlenet);
        assert_eq!(g.platform_id, "battlenet");
        assert!(!g.title.is_empty());
        assert!(g.install_dir.as_deref().is_some_and(|dir| !dir.is_empty()));
    }
}
