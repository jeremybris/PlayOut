use std::collections::HashMap;

use serde_json::{json, Value};

use super::steamcmd::{item_names_url, parse_item_names, parse_steamcmd_dlc, SteamcmdDlc};

fn manifest(size: i64) -> Value {
    json!({ "public": { "size": size.to_string() } })
}

fn dlc(app_id: i64, size_bytes: Option<i64>, steam_only: bool) -> SteamcmdDlc {
    SteamcmdDlc {
        app_id,
        size_bytes,
        steam_only,
    }
}

// parseSteamcmdDlc

#[test]
fn lists_the_dlc_with_their_windows_english_content_sizes() {
    let answer = json!({
        "status": "success",
        "data": {
            "251470": {
                "extended": { "listofdlc": "337840,337850,337860" },
                "depots": {
                    "251471": { "manifests": manifest(5000) },
                    "337841": { "dlcappid": "337840", "manifests": manifest(100) },
                    "337842": {
                        "dlcappid": "337840",
                        "config": { "oslist": "windows" },
                        "manifests": manifest(50)
                    },
                    "337843": {
                        "dlcappid": "337840",
                        "config": { "oslist": "macos" },
                        "manifests": manifest(999)
                    },
                    "337844": {
                        "dlcappid": "337840",
                        "config": { "language": "german" },
                        "manifests": manifest(999)
                    },
                    "337845": {
                        "dlcappid": "337840",
                        "config": { "lowviolence": "1" },
                        "manifests": manifest(999)
                    },
                    "337851": {
                        "dlcappid": "337850",
                        "config": { "osarch": "32" },
                        "manifests": manifest(70)
                    },
                    "337852": {
                        "dlcappid": "337850",
                        "config": { "osarch": "64" },
                        "manifests": manifest(80)
                    },
                    // A DLC Steam's list leaves out but which has content.
                    "337871": { "dlcappid": "337870", "manifests": manifest(10) },
                    "337872": { "dlcappid": "337870", "config": { "optionaldlc": "337870" } },
                    "branches": { "public": { "buildid": "1" } }
                }
            }
        }
    });
    assert_eq!(
        parse_steamcmd_dlc(&answer, 251470),
        vec![
            dlc(337840, Some(150), false),
            dlc(337850, Some(80), false),
            dlc(337860, None, false),
            dlc(337870, Some(10), true),
        ]
    );
}

#[test]
fn marks_every_dlc_steam_only_when_the_game_manages_its_dlc() {
    let answer = json!({
        "data": { "10": { "extended": { "listofdlc": "11,12" }, "depots": { "appmanagesdlc": "1" } } }
    });
    let steam_only: Vec<bool> = parse_steamcmd_dlc(&answer, 10)
        .iter()
        .map(|d| d.steam_only)
        .collect();
    assert_eq!(steam_only, vec![true, true]);
}

#[test]
fn is_empty_for_an_app_without_dlc_or_unknown_to_steamcmd() {
    assert_eq!(
        parse_steamcmd_dlc(&json!({ "data": { "10": {} } }), 10),
        vec![]
    );
    assert_eq!(parse_steamcmd_dlc(&json!({}), 10), vec![]);
}

// GetItems names

#[test]
fn reads_names_of_the_items_steam_knows() {
    let answer = json!({
        "response": {
            "store_items": [
                { "appid": 1, "name": " Dark World ", "success": 1 },
                { "appid": 2, "success": 2 },
                { "id": 3, "name": "Hidden", "success": 2 },
                { "appid": 4, "name": "Four" }
            ]
        }
    });
    assert_eq!(
        parse_item_names(&answer),
        HashMap::from([(1, "Dark World".to_string()), (4, "Four".to_string())])
    );
    assert_eq!(parse_item_names(&json!({})), HashMap::new());
}

#[test]
fn builds_the_request_with_every_id() {
    let url = url::Url::parse(&item_names_url(&[1, 2])).unwrap();
    assert_eq!(
        format!("{}{}", url.origin().ascii_serialization(), url.path()),
        "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/"
    );
    let input = url
        .query_pairs()
        .find(|(name, _)| name == "input_json")
        .map(|(_, value)| value.into_owned())
        .unwrap();
    let input: Value = serde_json::from_str(&input).unwrap();
    assert_eq!(input["ids"], json!([{ "appid": 1 }, { "appid": 2 }]));
}
