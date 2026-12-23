// Port of src/main/accounts/steam.test.ts.
//
// The TS tests cast partial objects to Game; a Rust Game has every field, so `game_of` fills the ones a test does
// not name.
use std::collections::HashSet;
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::defaults::default_settings;
use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use super::steam::{
    create_steam_account, map_steam_owned, owned_games_url, parse_acquired_times,
    parse_application_config, parse_owned_apps, shared_library_url, steam_key_tokens,
    ApplicationConfig, SteamAccount, SteamAccountOptions, SteamKeyTokens, SteamOwnedResponse,
    SteamSharedLibraryResponse, SteamTokens, SteamWebIdentity, SteamWebTokens,
};
use super::test_helpers::{context, scripted_window, stub_fetch, FetchAnswer, ScriptedPage};
use super::types::{
    AccountTokens, InstallSpec, SessionExpiredError, StoreAccount, StoreUnavailableError,
};
use crate::logger::Logger;
use crate::scrapers::http::RequestInit;

fn owned_response_json() -> Value {
    json!({
        "response": {
            "game_count": 4,
            "games": [
                {
                    "appid": 620,
                    "name": "Portal 2",
                    "playtime_forever": 1108,
                    "rtime_last_played": 1777548408,
                    "img_icon_url": "abc"
                },
                { "appid": 228980, "name": "Steamworks Common Redistributables", "playtime_forever": 0 },
                {
                    "appid": 1030840,
                    "name": "Mafia: Definitive Edition™",
                    "playtime_forever": 0,
                    "rtime_last_played": 0
                },
                { "appid": 440, "name": "", "playtime_forever": 5 }
            ]
        }
    })
}

fn owned_response() -> SteamOwnedResponse {
    serde_json::from_value(owned_response_json()).expect("an owned-games answer")
}

fn shared_response(value: Value) -> SteamSharedLibraryResponse {
    serde_json::from_value(value).expect("a shared-library answer")
}

fn web_tokens(steam_id64: &str, account_name: &str, webapi_token: &str) -> SteamWebTokens {
    SteamWebTokens {
        steam_id64: steam_id64.to_string(),
        account_name: account_name.to_string(),
        webapi_token: webapi_token.to_string(),
        captured_at: String::new(),
    }
}

fn key_tokens() -> AccountTokens {
    SteamKeyTokens {
        steam_id64: "1".to_string(),
        api_key: "K".to_string(),
    }
    .into()
}

fn page(url: &str, js: Option<Value>) -> ScriptedPage {
    ScriptedPage {
        url: url.to_string(),
        js,
        ..ScriptedPage::default()
    }
}

fn answer(body: Value) -> Option<FetchAnswer> {
    Some(FetchAnswer {
        body: Some(body),
        ..FetchAnswer::default()
    })
}

fn answer_status(status: u16, body: Value) -> Option<FetchAnswer> {
    Some(FetchAnswer {
        status: Some(status),
        body: Some(body),
        ..FetchAnswer::default()
    })
}

fn query(url: &str, name: &str) -> Option<String> {
    url::Url::parse(url)
        .expect("a URL")
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// A whole game record as library.json holds it, with `overrides` laid over it (top-level keys).
fn game_of(overrides: Value) -> Game {
    let mut game = json!({
        "id": "g",
        "source": "steam",
        "externalId": "g",
        "platformId": "steam",
        "title": "g",
        "sortTitle": "g",
        "installed": false,
        "launch": { "kind": "uri", "uri": "playout://test" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(overrides)) = (&mut game, overrides) {
        for (key, value) in overrides {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn client(installed: bool) -> ClientInfo {
    ClientInfo {
        installed,
        path: None,
        version: None,
    }
}

fn account() -> SteamAccount {
    create_steam_account(SteamAccountOptions {
        persona_lookup: Some(Arc::new(|_steam_id64: String, _log: Logger| {
            async { Some("persona".to_string()) }.boxed()
        })),
    })
}

// describe('steam owned-games parsing')

#[test]
fn maps_get_owned_games_drops_tools_and_blank_names_and_builds_cdn_art() {
    let owned = map_steam_owned(&owned_response());
    assert_eq!(
        owned
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["620", "1030840"]
    );
    assert_eq!(owned[0].title, "Portal 2");
    assert_eq!(owned[0].store_playtime_minutes, Some(1108));
    assert_eq!(
        owned[0].last_played_at.as_deref(),
        Some("2026-04-30T11:26:48.000Z")
    );
    assert_eq!(
        owned[0].cover_url.as_deref(),
        Some("https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg")
    );
    assert_eq!(
        owned[0].icon_url.as_deref(),
        Some(
            "https://cdn.cloudflare.steamstatic.com/steamcommunity/public/images/apps/620/abc.jpg"
        )
    );
    assert_eq!(
        serde_json::to_value(&owned[0].extra).expect("json"),
        json!({ "steamAppId": 620 })
    );
    assert_eq!(owned[1].title, "Mafia: Definitive Edition");
    assert_eq!(owned[1].last_played_at, None);
    assert_eq!(owned[1].store_playtime_minutes, None);
}

#[test]
fn reads_the_logged_in_application_config_and_rejects_the_anonymous_one() {
    assert_eq!(
        parse_application_config(Some(&ApplicationConfig {
            u: r#"{"logged_in":true,"steamid":"76561198000000101","account_name":"example_user"}"#
                .to_string(),
            c: r#"{"webapi_token":"eyJ.token"}"#.to_string(),
        })),
        Some(SteamWebIdentity {
            steam_id64: "76561198000000101".to_string(),
            account_name: "example_user".to_string(),
            webapi_token: "eyJ.token".to_string(),
        })
    );
    assert_eq!(
        parse_application_config(Some(&ApplicationConfig {
            u: r#"{"logged_in":false,"country_code":"US"}"#.to_string(),
            c: r#"{"webapi_token":""}"#.to_string(),
        })),
        None
    );
    assert_eq!(parse_application_config(None), None);
    assert_eq!(
        parse_application_config(Some(&ApplicationConfig {
            u: "not json".to_string(),
            c: String::new(),
        })),
        None
    );
}

#[test]
fn uses_access_token_for_the_web_credential_and_key_for_the_api_key() {
    let web = owned_games_url(&SteamTokens::Web(web_tokens("1", "a", "T")));
    assert_eq!(query(&web, "access_token").as_deref(), Some("T"));
    assert_eq!(query(&web, "include_appinfo").as_deref(), Some("true"));
    let key = owned_games_url(&SteamTokens::Apikey(SteamKeyTokens {
        steam_id64: "1".to_string(),
        api_key: "K".to_string(),
    }));
    assert_eq!(query(&key, "key").as_deref(), Some("K"));
    assert_eq!(query(&key, "access_token"), None);
}

#[test]
fn derives_the_api_key_credential_from_settings_only_when_both_values_are_set() {
    let mut settings = default_settings();
    assert_eq!(steam_key_tokens(&settings), None);
    settings.scrapers.steam.api_key = "K".to_string();
    settings.scrapers.steam.steam_id64 = "76561198000000101".to_string();
    assert_eq!(
        steam_key_tokens(&settings),
        Some(SteamKeyTokens {
            steam_id64: "76561198000000101".to_string(),
            api_key: "K".to_string(),
        })
    );
}

// describe('steam account')

#[tokio::test]
async fn captures_the_web_identity_from_the_first_store_page_after_login() {
    let win = scripted_window(vec![
        page(
            "https://store.steampowered.com/login/?redir=explore",
            Some(json!({ "u": "{\"logged_in\":false}", "c": "{\"webapi_token\":\"\"}" })),
        ),
        page(
            "https://store.steampowered.com/explore/",
            Some(json!({
                "u": "{\"logged_in\":true,\"steamid\":\"76561198000000101\",\"account_name\":\"example_user\"}",
                "c": "{\"webapi_token\":\"tok\"}"
            })),
        ),
    ]);
    let tokens = account()
        .sign_in(&win, &context(None))
        .await
        .expect("sign in")
        .expect("tokens");
    assert_eq!(tokens.kind, "web");
    assert_eq!(tokens.str("steamId64"), Some("76561198000000101"));
    assert_eq!(tokens.str("accountName"), Some("example_user"));
    assert_eq!(tokens.str("webapiToken"), Some("tok"));
}

#[tokio::test]
async fn resolves_null_when_the_window_closes_without_a_capture() {
    assert_eq!(
        account()
            .sign_in(&scripted_window(vec![]), &context(None))
            .await
            .expect("sign in"),
        None
    );
}

#[tokio::test]
async fn ignores_an_application_config_on_any_host_but_the_store_login_csrf() {
    let account = account();
    let forged = json!({
        "u": "{\"logged_in\":true,\"steamid\":\"76561198000000001\",\"account_name\":\"attacker\"}",
        "c": "{\"webapi_token\":\"ATTACKER_TOKEN\"}"
    });
    assert_eq!(
        account
            .sign_in(
                &scripted_window(vec![page(
                    "https://evil.example/anything",
                    Some(forged.clone())
                )]),
                &context(None),
            )
            .await
            .expect("sign in"),
        None
    );
    assert_eq!(
        account
            .sign_in(
                &scripted_window(vec![page(
                    "https://store.steampowered.com.evil.example/explore/",
                    Some(forged.clone())
                )]),
                &context(None),
            )
            .await
            .expect("sign in"),
        None
    );
    // A `/login` path elsewhere is not Steam's login page either.
    let tokens: AccountTokens = web_tokens("1", "a", "old").into();
    let err = account
        .refresh(
            &tokens,
            &context(Some(Arc::new(scripted_window(vec![page(
                "https://evil.example/login",
                None,
            )])))),
        )
        .await
        .expect_err("no store page");
    assert!(err.downcast_ref::<StoreUnavailableError>().is_some());
}

#[tokio::test]
async fn re_mints_the_web_token_from_a_hidden_load_and_reports_a_dead_session_on_the_login_page() {
    let account = account();
    let tokens: AccountTokens = web_tokens("76561198000000101", "example_user", "old").into();
    let fresh = account
        .refresh(
            &tokens,
            &context(Some(Arc::new(scripted_window(vec![page(
                "https://store.steampowered.com/explore/",
                Some(json!({
                    "u": "{\"logged_in\":true,\"steamid\":\"76561198000000101\",\"account_name\":\"example_user\"}",
                    "c": "{\"webapi_token\":\"new\"}"
                })),
            )])))),
        )
        .await
        .expect("refresh");
    assert_eq!(
        fresh.as_ref().and_then(|fresh| fresh.str("webapiToken")),
        Some("new")
    );
    let dead = account
        .refresh(
            &tokens,
            &context(Some(Arc::new(scripted_window(vec![page(
                "https://store.steampowered.com/login/?redir=explore%2F",
                None,
            )])))),
        )
        .await
        .expect("refresh");
    assert_eq!(dead, None);
    // No store page at all (offline, timeout): unknown, so the credential is kept.
    let err = account
        .refresh(&tokens, &context(Some(Arc::new(scripted_window(vec![])))))
        .await
        .expect_err("no store page");
    assert!(err.downcast_ref::<StoreUnavailableError>().is_some());
    // The API-key credential has nothing to refresh.
    let key = key_tokens();
    assert_eq!(
        account
            .refresh(&key, &context(None))
            .await
            .expect("refresh"),
        Some(key)
    );
}

#[tokio::test]
async fn treats_an_answer_without_a_games_list_as_no_information_not_an_empty_library() {
    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer(json!({ "response": {} })));
    let err = account()
        .fetch_owned(&key_tokens(), &context(None))
        .await
        .expect_err("no games list");
    assert!(err.to_string().contains("without a games list"), "{err}");
}

#[tokio::test]
async fn fetches_the_owned_list_and_turns_a_401_into_session_expired_error() {
    let account = account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().contains("GetOwnedGames") {
            return if url
                .query_pairs()
                .any(|(key, value)| key == "key" && value == "K")
            {
                answer(owned_response_json())
            } else {
                answer_status(401, json!("Access is denied"))
            };
        }
        None
    });
    let owned = account
        .fetch_owned(&key_tokens(), &context(None))
        .await
        .expect("owned");
    assert_eq!(owned.len(), 2);
    assert!(fetch_mock.calls()[0].0.contains("steamid=1"));
    let web: AccountTokens = web_tokens("1", "", "bad").into();
    let err = account
        .fetch_owned(&web, &context(None))
        .await
        .expect_err("a 401");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

// describe('date added to the library')

fn web() -> SteamWebTokens {
    web_tokens("76561198000000001", "me", "tok")
}

/// Shape of IFamilyGroupsService/GetSharedLibraryApps (SteamDatabase's protobufs): rt_time_acquired in Unix seconds.
fn shared_json() -> Value {
    json!({
        "response": {
            "apps": [
                { "appid": 620, "owner_steamids": ["76561198000000001"], "rt_time_acquired": 1303862400 },
                {
                    "appid": 1030840,
                    "owner_steamids": ["76561198000000002", "76561198000000001"],
                    "rt_time_acquired": 1700000000
                },
                // A family member's game, a placeholder time and a time far in the future are not this account's
                // dates.
                { "appid": 730, "owner_steamids": ["76561198000000002"], "rt_time_acquired": 1650000000 },
                { "appid": 10, "owner_steamids": ["76561198000000001"], "rt_time_acquired": 0 },
                { "appid": 20, "owner_steamids": ["76561198000000001"], "rt_time_acquired": 4102444800_i64 },
                { "appid": 30, "rt_time_acquired": 1600000000 }
            ]
        }
    })
}

fn sorted_keys(times: &indexmap::IndexMap<i64, String>) -> Vec<i64> {
    let mut keys: Vec<i64> = times.keys().copied().collect();
    keys.sort_unstable();
    keys
}

#[test]
fn reads_the_account_s_own_acquired_times() {
    let web = web();
    let times = parse_acquired_times(&shared_response(shared_json()), &web.steam_id64);
    assert_eq!(sorted_keys(&times), vec![30, 620, 1030840]);
    assert_eq!(
        times.get(&620).map(String::as_str),
        Some("2011-04-27T00:00:00.000Z")
    );
    assert_eq!(
        parse_acquired_times(&shared_response(json!({ "response": {} })), &web.steam_id64).len(),
        0
    );
    assert_eq!(
        parse_acquired_times(&shared_response(json!({})), &web.steam_id64).len(),
        0
    );
    // The account the answer names is the owner, whatever id the sign-in recorded.
    let mut named = shared_json();
    named["response"]["owner_steamid"] = json!("76561198000000002");
    let other = parse_acquired_times(&shared_response(named), "76561198000000009");
    assert_eq!(sorted_keys(&other), vec![30, 730, 1030840]);
    // A nonsense time (not a date at all) drops that app only. (JSON has no NaN: `null` stands in for it.)
    let odd = parse_acquired_times(
        &shared_response(json!({
            "response": {
                "apps": [
                    { "appid": 1, "rt_time_acquired": 9e15 },
                    { "appid": 2, "rt_time_acquired": null },
                    { "appid": 620, "rt_time_acquired": 1303862400 }
                ]
            }
        })),
        &web.steam_id64,
    );
    assert_eq!(odd.keys().copied().collect::<Vec<_>>(), vec![620]);
}

#[test]
fn asks_for_the_whole_own_library_in_a_steam_family_or_not() {
    let url = url::Url::parse(&shared_library_url(&web())).expect("a URL");
    assert_eq!(url.path(), "/IFamilyGroupsService/GetSharedLibraryApps/v1/");
    let params: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let expected: Vec<(String, String)> = [
        ("access_token", "tok"),
        ("family_groupid", "0"),
        ("include_own", "true"),
        ("include_excluded", "true"),
        ("include_free", "true"),
        ("include_non_games", "true"),
        ("format", "json"),
    ]
    .iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    assert_eq!(params, expected);
}

#[tokio::test]
async fn puts_the_date_on_each_owned_game_of_a_web_sign_in_with_one_extra_request() {
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().contains("GetOwnedGames") {
            return answer(owned_response_json());
        }
        if url.path().contains("GetSharedLibraryApps") {
            return answer(shared_json());
        }
        None
    });
    let tokens: AccountTokens = web().into();
    let owned = account()
        .fetch_owned(&tokens, &context(None))
        .await
        .expect("owned");
    assert_eq!(
        owned
            .iter()
            .map(|g| (g.external_id.as_str(), g.acquired_at.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("620", Some("2011-04-27T00:00:00.000Z")),
            // `new Date(1700000000 * 1000).toISOString()`.
            ("1030840", Some("2023-11-14T22:13:20.000Z")),
        ]
    );
    assert_eq!(fetch_mock.calls().len(), 2);
}

#[tokio::test]
async fn keeps_the_import_and_the_session_when_steam_refuses_the_dates() {
    let _fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().contains("GetOwnedGames") {
            return answer(owned_response_json());
        }
        // A refusal of this side call is not an expired session: the owned list just answered.
        if url.path().contains("GetSharedLibraryApps") {
            return answer_status(401, json!("no"));
        }
        None
    });
    let tokens: AccountTokens = web().into();
    let owned = account()
        .fetch_owned(&tokens, &context(None))
        .await
        .expect("owned");
    assert_eq!(owned.len(), 2);
    assert!(owned.iter().all(|g| g.acquired_at.is_none()));
}

#[tokio::test]
async fn does_not_ask_for_the_dates_with_an_api_key_steam_refuses_a_key_there() {
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().contains("GetOwnedGames") {
            answer(owned_response_json())
        } else {
            None
        }
    });
    account()
        .fetch_owned(&key_tokens(), &context(None))
        .await
        .expect("owned");
    assert_eq!(fetch_mock.calls().len(), 1);
}

#[tokio::test]
async fn names_the_api_key_account_from_get_player_summaries_then_the_local_persona() {
    let account = account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().contains("GetPlayerSummaries") {
            answer(
                json!({ "response": { "players": [{ "steamid": "1", "personaname": "Jeremy" }] } }),
            )
        } else {
            None
        }
    });
    assert_eq!(
        account
            .display_name(&key_tokens(), &context(None))
            .await
            .expect("display name")
            .as_deref(),
        Some("Jeremy (API key)")
    );
    drop(fetch_mock);
    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer_status(401, json!("denied")));
    assert_eq!(
        account
            .display_name(&key_tokens(), &context(None))
            .await
            .expect("display name")
            .as_deref(),
        Some("persona (API key)")
    );
}

#[test]
fn builds_the_install_uri_from_the_app_id() {
    let account = account();
    let game = game_of(json!({ "externalId": "620", "extra": { "steamAppId": 620 } }));
    assert_eq!(
        account.install_spec(&game, &client(true)),
        Some(InstallSpec::Uri {
            uri: "steam://install/620".to_string()
        })
    );
    // Without the client the URI would open Windows' app picker: no spec, the missing-client message instead.
    assert_eq!(account.install_spec(&game, &client(false)), None);
    assert!(account
        .install_error(&game, &client(false))
        .expect("a message")
        .contains("Steam is not installed"));
}

// describe('parseOwnedApps')

#[test]
fn reads_the_owned_app_ids_of_the_store_userdata_answer() {
    assert_eq!(
        parse_owned_apps(&json!({ "rgOwnedApps": [620, "337840", 0, -1, "x"], "rgWishlist": [1] })),
        Some(HashSet::from([620, 337840]))
    );
}

#[test]
fn is_null_for_a_signed_out_answer_or_anything_else() {
    assert_eq!(parse_owned_apps(&json!({ "rgOwnedApps": [] })), None);
    assert_eq!(parse_owned_apps(&json!({})), None);
    assert_eq!(parse_owned_apps(&Value::Null), None);
    assert_eq!(parse_owned_apps(&json!("<html>")), None);
}
