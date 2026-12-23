// Port of src/main/accounts/xbox.test.ts.
//
// The TS tests cast partial objects to Game; a Rust Game has every field, so `game_of` fills the ones a test does
// not name.

use std::collections::HashMap;

use indexmap::IndexMap;
use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use super::test_helpers::{
    context, request_body, scripted_window, stub_fetch, FetchAnswer, ScriptedPage,
};
use super::types::{AccountTokens, InstallSpec, SessionExpiredError, StoreAccount};
use super::xbox::{
    clean_xbox_title, code_from_redirect, create_xbox_account, map_title_history, parse_user_stats,
    MsaTokenResponse, TitleHubResponse, UserStatsResponse, XblTokenResponse, XboxTokens,
};
use crate::scrapers::http::RequestInit;

fn titles_json() -> Value {
    json!({
        "xuid": "2535",
        "titles": [
            {
                "titleId": "1234567890",
                "pfn": "Microsoft.Conker_8wekyb3d8bbwe",
                "productId": "9NBLGGH4R2R6",
                "type": "Game",
                "name": "Conker: Live and Reloaded for Windows 10",
                "devices": ["PC", "XboxOne"],
                "images": [
                    { "type": "Poster", "url": "https://img/poster.jpg" },
                    { "type": "SuperHeroArt", "url": "https://img/hero.jpg" }
                ],
                "detail": {
                    "developerName": "Rare",
                    "publisherName": "Xbox Game Studios",
                    "releaseDate": "2005-06-21T00:00:00.000Z"
                },
                "titleHistory": { "lastTimePlayed": "2026-10-01T10:00:00.000Z" }
            },
            { "titleId": "2", "pfn": "Some.App_abc", "type": "App", "name": "An app", "devices": ["PC"] },
            {
                "titleId": "3",
                "pfn": "Console.Only_abc",
                "type": "Game",
                "name": "Console only",
                "devices": ["XboxOne"]
            },
            { "titleId": "4", "pfn": "", "type": "Game", "name": "No pfn", "devices": ["PC"] }
        ]
    })
}

fn titles() -> TitleHubResponse {
    serde_json::from_value(titles_json()).expect("a title history")
}

fn iso_in(ms_from_now: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::milliseconds(ms_from_now))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn tokens() -> XboxTokens {
    XboxTokens {
        kind: "msa".to_string(),
        access_token: "msa".to_string(),
        refresh_token: "ref".to_string(),
        msa_expires_at: iso_in(3_600_000),
        xsts_token: "xsts".to_string(),
        uhs: "uhs1".to_string(),
        xid: "2535".to_string(),
        gamertag: Some("JeremyB".to_string()),
        xsts_not_after: iso_in(3_600_000),
        extra: IndexMap::new(),
    }
}

fn account_tokens(tokens: &XboxTokens) -> AccountTokens {
    tokens.to_account_tokens().expect("account tokens")
}

fn xbox_tokens(tokens: &AccountTokens) -> XboxTokens {
    XboxTokens::from_account_tokens(tokens).expect("xbox tokens")
}

fn answer(body: Value) -> Option<FetchAnswer> {
    Some(FetchAnswer {
        body: Some(body),
        ..Default::default()
    })
}

fn answer_status(status: u16, body: Value) -> Option<FetchAnswer> {
    Some(FetchAnswer {
        status: Some(status),
        body: Some(body),
        ..Default::default()
    })
}

fn live_routes(url: &url::Url) -> Option<FetchAnswer> {
    match url.host_str() {
        Some("user.auth.xboxlive.com") => answer(json!({ "Token": "user" })),
        Some("xsts.auth.xboxlive.com") => answer(json!({
            "Token": "xsts2",
            "NotAfter": "2026-11-02T00:00:00.000Z",
            "DisplayClaims": { "xui": [{ "uhs": "uhs2", "xid": "2535", "gtg": "JeremyB" }] }
        })),
        _ => None,
    }
}

/// `new Headers(init.headers).get(name)`.
fn header(init: &RequestInit, name: &str) -> Option<String> {
    init.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.to_string())
}

/// A whole game record as library.json holds it, with `overrides` laid over it (top-level keys).
fn game_of(overrides: Value) -> Game {
    let mut game = json!({
        "id": "g",
        "source": "xbox",
        "externalId": "g",
        "platformId": "pc",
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

// --- xbox parsing ---

#[test]
fn reads_the_code_from_the_desktop_redirect_only() {
    assert_eq!(
        code_from_redirect("https://login.live.com/oauth20_desktop.srf?code=M.C123456789&lc=1033"),
        Some("M.C123456789".to_string())
    );
    assert_eq!(
        code_from_redirect("https://login.live.com/oauth20_authorize.srf?client_id=x"),
        None
    );
}

#[test]
fn cleans_windows_suffixes_from_titles() {
    assert_eq!(
        clean_xbox_title("Conker: Live and Reloaded for Windows 10"),
        "Conker: Live and Reloaded"
    );
    assert_eq!(clean_xbox_title("Forza Horizon 5 (PC)"), "Forza Horizon 5");
    assert_eq!(
        clean_xbox_title("Halo Infinite - Windows 10"),
        "Halo Infinite"
    );
    assert_eq!(clean_xbox_title("Sea of Thieves™"), "Sea of Thieves");
}

#[test]
fn keeps_pc_games_with_a_package_family_name_and_maps_ids_art_and_dates() {
    let minutes = HashMap::from([("1234567890".to_string(), 95_i64)]);
    let owned = map_title_history(&titles(), Some(&minutes));
    assert_eq!(owned.len(), 1);
    let game = &owned[0];
    assert_eq!(game.external_id, "Microsoft.Conker_8wekyb3d8bbwe");
    assert_eq!(game.title, "Conker: Live and Reloaded");
    assert_eq!(game.cover_url.as_deref(), Some("https://img/poster.jpg"));
    assert_eq!(game.hero_url.as_deref(), Some("https://img/hero.jpg"));
    assert_eq!(game.developer.as_deref(), Some("Rare"));
    assert_eq!(game.publisher.as_deref(), Some("Xbox Game Studios"));
    assert_eq!(game.release_date.as_deref(), Some("2005-06-21"));
    assert_eq!(
        game.last_played_at.as_deref(),
        Some("2026-10-01T10:00:00.000Z")
    );
    assert_eq!(game.store_playtime_minutes, Some(95));
    assert_eq!(
        game.extra,
        Some(IndexMap::from([
            ("titleId".to_string(), json!("1234567890")),
            ("storeId".to_string(), json!("9NBLGGH4R2R6")),
        ]))
    );
    let stats: UserStatsResponse = serde_json::from_value(json!({
        "statlistscollection": [
            {
                "stats": [
                    { "titleid": "1", "value": "42" },
                    { "titleid": "2", "value": "0" }
                ]
            }
        ]
    }))
    .expect("user stats");
    assert_eq!(
        parse_user_stats(&stats),
        HashMap::from([("1".to_string(), 42_i64)])
    );
}

// --- xbox account ---

#[tokio::test]
async fn exchanges_the_code_and_chains_the_xbl_and_xsts_tokens() {
    let account = create_xbox_account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/oauth20_token.srf" {
            return answer(
                json!({ "access_token": "msa", "refresh_token": "ref", "expires_in": 3600 }),
            );
        }
        live_routes(url)
    });
    let window = scripted_window(vec![ScriptedPage {
        url: "https://login.live.com/oauth20_desktop.srf?code=M.C987654321&lc=1033".to_string(),
        loaded: Some(false),
        ..Default::default()
    }]);
    let signed_in = account
        .sign_in(&window, &context(None))
        .await
        .expect("sign-in")
        .expect("tokens");
    let result = xbox_tokens(&signed_in);
    assert_eq!(result.kind, "msa");
    assert_eq!(result.xsts_token, "xsts2");
    assert_eq!(result.uhs, "uhs2");
    assert_eq!(result.xid, "2535");
    assert_eq!(result.gamertag.as_deref(), Some("JeremyB"));
    let calls = fetch_mock.calls();
    assert!(
        request_body(Some(&calls[0].1)).contains("grant_type=authorization_code&code=M.C987654321")
    );
    assert_eq!(
        account
            .display_name(&signed_in, &context(None))
            .await
            .expect("display name")
            .as_deref(),
        Some("JeremyB")
    );
}

#[tokio::test]
async fn refreshes_xsts_only_while_the_msa_token_lives_the_whole_chain_afterwards() {
    let account = create_xbox_account();
    let tokens = tokens();
    assert_eq!(
        account
            .refresh(&account_tokens(&tokens), &context(None))
            .await
            .expect("refresh"),
        Some(account_tokens(&tokens))
    );
    let stale_xsts = XboxTokens {
        xsts_not_after: iso_in(-1),
        ..tokens.clone()
    };
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/oauth20_token.srf" {
            answer_status(400, json!({ "error": "invalid_grant" }))
        } else {
            live_routes(url)
        }
    });
    let refreshed = account
        .refresh(&account_tokens(&stale_xsts), &context(None))
        .await
        .expect("refresh")
        .expect("tokens");
    assert_eq!(xbox_tokens(&refreshed).xsts_token, "xsts2");
    assert!(!fetch_mock
        .calls()
        .iter()
        .any(|call| call.0.contains("oauth20_token")));
    drop(fetch_mock);

    let stale_all = XboxTokens {
        msa_expires_at: iso_in(-1),
        ..stale_xsts.clone()
    };
    let fetch_mock = stub_fetch(|url: &url::Url, init: &RequestInit| {
        if url.path() == "/oauth20_token.srf" {
            if request_body(Some(init)).contains("grant_type=refresh_token&refresh_token=ref") {
                answer(
                    json!({ "access_token": "msa2", "refresh_token": "ref2", "expires_in": 3600 }),
                )
            } else {
                answer_status(400, json!({ "error": "invalid_grant" }))
            }
        } else {
            live_routes(url)
        }
    });
    let fresh = account
        .refresh(&account_tokens(&stale_all), &context(None))
        .await
        .expect("refresh")
        .expect("tokens");
    let fresh = xbox_tokens(&fresh);
    assert_eq!(fresh.access_token, "msa2");
    assert_eq!(fresh.refresh_token, "ref2");
    assert_eq!(fresh.xsts_token, "xsts2");
    drop(fetch_mock);

    let fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer_status(
            400,
            json!({ "error": "invalid_grant", "error_description": "expired" }),
        )
    });
    assert_eq!(
        account
            .refresh(&account_tokens(&stale_all), &context(None))
            .await
            .expect("refresh"),
        None
    );
    drop(fetch_mock);

    // A 5xx from the token endpoint is not a rejected credential: rethrown, tokens kept.
    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer_status(503, json!("down")));
    let err = account
        .refresh(&account_tokens(&stale_all), &context(None))
        .await
        .expect_err("a 503 is rethrown");
    assert!(err.to_string().contains("503"), "{err}");
}

#[tokio::test]
async fn fetches_the_title_history_with_the_xbl3_0_header_and_merges_minutes_played() {
    let account = create_xbox_account();
    let tokens = account_tokens(&tokens());
    let fetch_mock = stub_fetch(|url: &url::Url, init: &RequestInit| {
        let auth = header(init, "authorization");
        if auth.as_deref() != Some("XBL3.0 x=uhs1;xsts") {
            return answer_status(401, json!(""));
        }
        match url.host_str() {
            Some("titlehub.xboxlive.com") => answer(titles_json()),
            Some("userstats.xboxlive.com") => answer(json!({
                "statlistscollection": [{ "stats": [{ "titleid": "1234567890", "value": "123" }] }]
            })),
            _ => None,
        }
    });
    let owned = account
        .fetch_owned(&tokens, &context(None))
        .await
        .expect("owned games");
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].store_playtime_minutes, Some(123));
    assert!(fetch_mock.calls()[0].0.contains(
        "/users/xuid(2535)/titles/titlehistory/decoration/detail,image,gamepass,productId"
    ));
    drop(fetch_mock);

    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer_status(401, json!("")));
    let err = account
        .fetch_owned(&tokens, &context(None))
        .await
        .expect_err("a 401 ends the session");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some(), "{err}");
}

// Not in the TS file: the two rejections of the Xbox Live step, which the TS tells apart by an un-awaited return.
#[tokio::test]
async fn an_xbox_live_rejection_keeps_the_sign_in_only_after_a_fresh_msa_token() {
    let account = create_xbox_account();
    let _fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/oauth20_token.srf" {
            answer(json!({ "access_token": "msa2", "refresh_token": "ref2", "expires_in": 3600 }))
        } else {
            answer_status(401, json!(""))
        }
    });
    let stale_xsts = XboxTokens {
        xsts_not_after: iso_in(-1),
        ..tokens()
    };
    assert_eq!(
        account
            .refresh(&account_tokens(&stale_xsts), &context(None))
            .await
            .expect("refresh"),
        None
    );
    let stale_all = XboxTokens {
        msa_expires_at: iso_in(-1),
        ..stale_xsts
    };
    let err = account
        .refresh(&account_tokens(&stale_all), &context(None))
        .await
        .expect_err("the rejection is thrown, the credential kept");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some(), "{err}");
}

// Not in the TS file: an unreadable title list is a failed import, not an empty library.
#[test]
fn a_malformed_title_list_is_an_error_and_a_missing_one_is_empty() {
    for bad in [json!({ "titles": {} }), json!({ "titles": [null] })] {
        assert!(serde_json::from_value::<TitleHubResponse>(bad).is_err());
    }
    for none in [json!({}), json!({ "titles": null })] {
        let data: TitleHubResponse = serde_json::from_value(none).expect("a title history");
        assert!(map_title_history(&data, None).is_empty());
    }
}

// Not in the TS file: the zoned date spellings `Date.parse` reads.
#[test]
fn reads_last_played_dates_with_a_zone_in_every_iso_spelling() {
    for (text, expected) in [
        ("2026-10-01T10:00:00.1234567Z", "2026-10-01T10:00:00.123Z"),
        ("2026-10-01T10:00Z", "2026-10-01T10:00:00.000Z"),
        ("2026-10-01T12:00:00+0200", "2026-10-01T10:00:00.000Z"),
    ] {
        let mut json = titles_json();
        json["titles"][0]["titleHistory"]["lastTimePlayed"] = json!(text);
        let data: TitleHubResponse = serde_json::from_value(json).expect("a title history");
        assert_eq!(
            map_title_history(&data, None)[0].last_played_at.as_deref(),
            Some(expected),
            "{text}"
        );
    }
}

// Not in the TS file: ids and lifetimes the TS coerces, whichever of text and number the service sends.
#[test]
fn reads_ids_and_lifetimes_sent_as_text_or_number() {
    for (body, expected) in [
        (json!({ "expires_in": "3600" }), Some(3600.0)),
        (json!({ "expires_in": 60 }), Some(60.0)),
        (json!({ "expires_in": null }), None),
        (json!({}), None),
    ] {
        let data: MsaTokenResponse = serde_json::from_value(body).expect("a token answer");
        assert_eq!(data.expires_in, expected);
    }
    let xsts: XblTokenResponse = serde_json::from_value(json!({
        "DisplayClaims": { "xui": [{ "uhs": 12, "xid": 2535 }] }
    }))
    .expect("an XSTS answer");
    let claims = xsts
        .display_claims
        .and_then(|claims| claims.xui)
        .expect("xui");
    let claim = &claims[0];
    assert_eq!(claim.uhs.as_deref(), Some("12"));
    assert_eq!(claim.xid.as_deref(), Some("2535"));
}

#[test]
fn prefers_the_xbox_app_uri_and_falls_back_to_the_store_page() {
    let account = create_xbox_account();
    let game = game_of(json!({
        "externalId": "Microsoft.Conker_8wekyb3d8bbwe",
        "extra": { "storeId": "9NBLGGH4R2R6" }
    }));
    assert_eq!(
        account.install_spec(&game, &client(true)),
        Some(InstallSpec::Uri {
            uri: "msxbox://game/?productId=9NBLGGH4R2R6".to_string()
        })
    );
    assert_eq!(
        account.install_spec(&game, &client(false)),
        Some(InstallSpec::Uri {
            uri: "ms-windows-store://pdp/?ProductId=9NBLGGH4R2R6".to_string()
        })
    );
    assert_eq!(
        account.install_spec(
            &game_of(json!({ "externalId": "x", "extra": {} })),
            &client(true)
        ),
        None
    );
}
