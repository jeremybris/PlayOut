use indexmap::IndexMap;
use playout_shared::types::{LaunchSpec, OwnedGame, StoreSourceId};
use serde_json::{json, Value};

use super::install_uri::{
    install_launch_spec, install_uri_for, is_allowed_install_uri, ms_store_uri_for,
    store_downloads_page,
};
use crate::store::settings_schema::STORE_SOURCE_IDS;

/// `{ externalId, extra }` of the TS tests.
fn ids(external_id: &str, extra: Option<Value>) -> OwnedGame {
    let extra = extra.map(|value| {
        value
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<IndexMap<String, Value>>()
            })
            .unwrap_or_default()
    });
    OwnedGame {
        external_id: external_id.to_string(),
        extra,
        ..Default::default()
    }
}

#[test]
fn builds_each_store_form_from_the_provider_ids() {
    assert_eq!(
        install_uri_for(
            StoreSourceId::Steam,
            &ids("620", Some(json!({ "steamAppId": 620 })))
        )
        .as_deref(),
        Some("steam://install/620")
    );
    assert_eq!(
        install_uri_for(
            StoreSourceId::Epic,
            &ids("Alan Wake", Some(json!({ "epicAppName": "Alan Wake" })))
        )
        .as_deref(),
        Some("com.epicgames.launcher://apps/Alan%20Wake?action=install")
    );
    assert_eq!(
        install_uri_for(StoreSourceId::Gog, &ids("1207658924", None)).as_deref(),
        Some("goggalaxy://openGameView/1207658924")
    );
    assert_eq!(
        install_uri_for(
            StoreSourceId::Xbox,
            &ids(
                "Microsoft.Conker_8wekyb3d8bbwe",
                Some(json!({ "storeId": "9NBLGGH4R2R6" }))
            )
        )
        .as_deref(),
        Some("msxbox://game/?productId=9NBLGGH4R2R6")
    );
    assert_eq!(
        install_uri_for(
            StoreSourceId::Ea,
            &ids("1028663", Some(json!({ "contentId": "1028663" })))
        )
        .as_deref(),
        Some("origin2://game/launch/?offerIds=1028663")
    );
    assert_eq!(
        install_uri_for(
            StoreSourceId::Ubisoft,
            &ids("5595", Some(json!({ "ubisoftId": "5595" })))
        )
        .as_deref(),
        Some("uplay://install/5595")
    );
    assert_eq!(
        install_uri_for(StoreSourceId::Battlenet, &ids("WoW", None)),
        None
    );
    assert_eq!(
        ms_store_uri_for(&ids("x", Some(json!({ "storeId": "9NBLGGH4R2R6" })))).as_deref(),
        Some("ms-windows-store://pdp/?ProductId=9NBLGGH4R2R6")
    );
}

#[test]
fn refuses_ids_that_are_not_what_the_scheme_expects() {
    assert_eq!(
        install_uri_for(StoreSourceId::Steam, &ids("not-a-number", None)),
        None
    );
    assert_eq!(
        install_uri_for(StoreSourceId::Xbox, &ids("pfn", Some(json!({})))),
        None
    );
    assert_eq!(
        install_uri_for(
            StoreSourceId::Xbox,
            &ids("pfn", Some(json!({ "storeId": "bad id/.." })))
        ),
        None
    );
    assert_eq!(
        install_uri_for(StoreSourceId::Ea, &ids("path:abc", None)),
        None
    );
    assert_eq!(
        install_uri_for(StoreSourceId::Ubisoft, &ids("abc", None)),
        None
    );
}

#[test]
fn allow_lists_the_store_schemes_only() {
    assert!(is_allowed_install_uri("steam://install/620"));
    assert!(is_allowed_install_uri(
        "COM.EPICGAMES.LAUNCHER://apps/x?action=install"
    ));
    assert!(is_allowed_install_uri(
        "ms-windows-store://pdp/?ProductId=1"
    ));
    assert!(!is_allowed_install_uri("https://example.com"));
    assert!(!is_allowed_install_uri(
        "file:///C:/Windows/System32/calc.exe"
    ));
    assert!(!is_allowed_install_uri("javascript:alert(1)"));
    assert!(!is_allowed_install_uri("steam.exe"));
}

#[test]
fn opens_each_stores_downloads_steam_or_library_page_to_pause_a_download_there_all_allow_listed() {
    assert_eq!(
        store_downloads_page(StoreSourceId::Steam),
        "steam://open/downloads"
    );
    assert_eq!(
        store_downloads_page(StoreSourceId::Gog),
        "goggalaxy://openGameView"
    );
    for source in STORE_SOURCE_IDS {
        assert!(is_allowed_install_uri(&store_downloads_page(source)));
    }
}

#[test]
fn gives_every_owned_record_a_launch_the_install_uri_a_battlenet_marker_or_the_library_page() {
    assert_eq!(
        install_launch_spec(StoreSourceId::Steam, &ids("620", None)),
        LaunchSpec::Uri {
            uri: "steam://install/620".to_string()
        }
    );
    assert_eq!(
        install_launch_spec(StoreSourceId::Battlenet, &ids("WoW", None)),
        LaunchSpec::Uri {
            uri: "battlenet://WoW".to_string()
        }
    );
    assert_eq!(
        install_launch_spec(StoreSourceId::Xbox, &ids("pfn", Some(json!({})))),
        LaunchSpec::Uri {
            uri: "msxbox://".to_string()
        }
    );
    assert_eq!(
        install_launch_spec(StoreSourceId::Ea, &ids("path:abc", None)),
        LaunchSpec::Uri {
            uri: "origin2://library/open".to_string()
        }
    );
}
