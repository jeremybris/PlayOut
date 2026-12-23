use serde_json::{json, Value};

use crate::types::Game;
use crate::web_viewer::{
    is_steam_app_id, is_steam_link_kind, steam_link_url, steam_links_app_id, steam_workshop_shown,
    steam_workshop_unknown, SteamLinkKind, WebViewerAction, WebViewerState, CLOSED_WEB_VIEWER,
    STEAM_LINK_KINDS, WEB_VIEWER_ACTIONS,
};

/// The TS `game(over)`: a Steam game `1794680` with empty metadata, `over`'s fields laid over it. Built from JSON as
/// the library file holds it, so the odd `extra` values of the fallback test can be given too.
fn game(over: Value) -> Game {
    let mut base = json!({
        "id": "steam:1794680",
        "source": "steam",
        "externalId": "1794680",
        "platformId": "steam",
        "title": "Game",
        "sortTitle": "game",
        // The TS helper casts a partial object to Game; the Rust record needs every required field.
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1794680" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2024-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Some(base), Some(over)) = (base.as_object_mut(), over.as_object()) {
        for (key, value) in over {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a test game")
}

// steamLinkUrl

#[test]
fn builds_each_link_for_a_steam_app() {
    assert_eq!(
        steam_link_url(SteamLinkKind::Store, 620).unwrap(),
        "https://store.steampowered.com/app/620/"
    );
    assert_eq!(
        steam_link_url(SteamLinkKind::Workshop, 620).unwrap(),
        "https://steamcommunity.com/app/620/workshop/"
    );
    assert_eq!(
        steam_link_url(SteamLinkKind::Guides, 620).unwrap(),
        "https://steamcommunity.com/app/620/guides/"
    );
    assert_eq!(
        steam_link_url(SteamLinkKind::Pcgamingwiki, 620).unwrap(),
        "https://www.pcgamingwiki.com/api/appid.php?appid=620"
    );
}

#[test]
fn refuses_anything_that_is_not_an_app_id() {
    for bad in [0_i64, -1, 1 << 40] {
        assert!(steam_link_url(SteamLinkKind::Store, bad).is_err());
    }
    // 1.5 and NaN cannot be given to steam_link_url (its app id is an integer): the check behind it refuses them.
    for bad in [0.0, -1.0, 1.5, f64::NAN, 2_f64.powi(40)] {
        assert!(!is_steam_app_id(bad));
    }
    assert!(is_steam_app_id(620.0));
    assert!(steam_link_url(SteamLinkKind::Store, (1 << 31) - 1).is_ok());
    assert!(steam_link_url(SteamLinkKind::Store, 1 << 31).is_err());
}

#[test]
fn keeps_the_grid_order_and_knows_its_kinds() {
    let names: Vec<&str> = STEAM_LINK_KINDS.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(names, ["store", "workshop", "pcgamingwiki", "guides"]);
    assert_eq!(
        serde_json::to_value(STEAM_LINK_KINDS).unwrap(),
        json!(["store", "workshop", "pcgamingwiki", "guides"])
    );
    assert!(is_steam_link_kind("guides"));
    assert!(!is_steam_link_kind("evil"));
    assert_eq!(
        "guides".parse::<SteamLinkKind>().unwrap(),
        SteamLinkKind::Guides
    );
    assert!("evil".parse::<SteamLinkKind>().is_err());
}

// steamLinksAppId

#[test]
fn takes_steam_games_only_by_their_app_id() {
    assert_eq!(steam_links_app_id(&game(json!({}))), Some(1794680));
    assert_eq!(
        steam_links_app_id(&game(json!({ "extra": { "steamAppId": 620 } }))),
        Some(620)
    );
    assert_eq!(
        steam_links_app_id(&game(
            json!({ "source": "gog", "extra": { "steamAppId": 620 } })
        )),
        None
    );
    assert_eq!(
        steam_links_app_id(&game(json!({ "source": "rom", "externalId": "123" }))),
        None
    );
    assert_eq!(
        steam_links_app_id(&game(json!({ "externalId": "not-a-number" }))),
        None
    );
    assert_eq!(
        steam_links_app_id(&game(json!({ "externalId": "12abc" }))),
        None
    );
}

#[test]
fn falls_back_to_the_external_id_when_extra_steam_app_id_is_not_usable() {
    let odd = |external_id: &str, steam_app_id: Value| {
        game(json!({ "externalId": external_id, "extra": { "steamAppId": steam_app_id } }))
    };
    assert_eq!(steam_links_app_id(&odd("620", json!(""))), Some(620));
    assert_eq!(steam_links_app_id(&odd("620", json!("abc"))), Some(620));
    assert_eq!(steam_links_app_id(&odd("620", json!(0))), Some(620));
    assert_eq!(steam_links_app_id(&odd("", json!(""))), None);
}

// steamWorkshopShown

#[test]
fn shows_the_workshop_only_when_steam_said_there_is_one() {
    assert!(!steam_workshop_shown(&game(json!({}))));
    assert!(!steam_workshop_shown(&game(
        json!({ "metadata": { "steamTags": { "tags": ["Action"] } } })
    )));
    assert!(steam_workshop_shown(&game(
        json!({ "metadata": { "steamTags": { "tags": [], "workshop": true } } })
    )));
    assert!(!steam_workshop_shown(&game(
        json!({ "metadata": { "steamTags": { "tags": [], "workshop": false } } })
    )));
}

// steamWorkshopUnknown

#[test]
fn is_a_steam_game_with_links_whose_workshop_answer_is_not_known_the_page_asks_main() {
    assert!(steam_workshop_unknown(&game(json!({}))));
    assert!(steam_workshop_unknown(&game(
        json!({ "metadata": { "steamTags": { "tags": ["Action"] } } })
    )));
    assert!(!steam_workshop_unknown(&game(
        json!({ "metadata": { "steamTags": { "tags": [], "workshop": false } } })
    )));
    assert!(!steam_workshop_unknown(&game(
        json!({ "metadata": { "steamTags": { "tags": [], "workshop": true } } })
    )));
    assert!(!steam_workshop_unknown(&game(
        json!({ "source": "gog", "extra": { "steamAppId": 620 } })
    )));
    assert!(!steam_workshop_unknown(&game(json!({ "externalId": "x" }))));
}

// Not in the TS file: the wire format of the viewer's state and actions, which the port must keep.

#[test]
fn keeps_the_wire_format_of_the_viewer_state_and_actions() {
    assert_eq!(
        serde_json::to_value(CLOSED_WEB_VIEWER).unwrap(),
        json!({ "open": false, "canGoBack": false, "canGoForward": false, "loading": false })
    );
    assert_eq!(WebViewerState::default(), CLOSED_WEB_VIEWER);
    assert_eq!(
        serde_json::to_value(WEB_VIEWER_ACTIONS).unwrap(),
        json!([
            "back",
            "forward",
            "reload",
            "external",
            "open-link",
            "dismiss-link"
        ])
    );
    assert_eq!(
        "dismiss-link".parse::<WebViewerAction>().unwrap(),
        WebViewerAction::DismissLink
    );
}
