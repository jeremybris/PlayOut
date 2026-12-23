use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use crate::scrapers::http::RequestInit;

use super::epic::{
    catalog_skip_reason, create_epic_account, filter_library_records, is_redirect_page,
    launcher_redirect_code, map_catalog_item, map_token_response, parse_redirect_document,
    EpicCatalogItem, EpicLibraryRecord, EpicTokenResponse, EpicTokens, EPIC_LOGIN_URL,
};
use super::test_helpers::{
    context, request_body, scripted_window, stub_fetch, FetchAnswer, ScriptedPage,
};
use super::types::{AccountTokens, SessionExpiredError, StoreAccount};

fn token_body() -> Value {
    json!({
        "access_token": "acc",
        "expires_in": 28800,
        "expires_at": "2026-11-02T00:00:00.000Z",
        "refresh_token": "ref",
        "refresh_expires": 2592000,
        "account_id": "acct1",
        "displayName": "Jeremy"
    })
}

fn token_response(body: Value) -> EpicTokenResponse {
    serde_json::from_value(body).expect("a token response")
}

fn fortnite_json() -> Value {
    json!({
        "id": "cat1",
        "title": "Alan Wake™",
        "developer": "Remedy",
        "keyImages": [
            { "type": "DieselGameBoxTall", "url": "https://cdn1.epicgames.com/tall.jpg" },
            { "type": "DieselGameBoxLogo", "url": "https://cdn1.epicgames.com/logo.png" }
        ],
        "categories": [{ "path": "games" }, { "path": "applications" }],
        "releaseInfo": [{ "appId": "AlanWake", "dateAdded": "2021-10-05T12:00:00.000Z" }]
    })
}

/// `{ ...base, ...patch }`.
fn with(mut base: Value, patch: Value) -> Value {
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

fn catalog_item(value: Value) -> EpicCatalogItem {
    serde_json::from_value(value).expect("a catalog item")
}

fn fortnite() -> EpicCatalogItem {
    catalog_item(fortnite_json())
}

fn record(app_name: &str, namespace: &str, catalog_item_id: &str) -> EpicLibraryRecord {
    EpicLibraryRecord {
        app_name: Some(app_name.to_string()),
        namespace: Some(namespace.to_string()),
        catalog_item_id: Some(catalog_item_id.to_string()),
        ..EpicLibraryRecord::default()
    }
}

fn iso_in(ms_from_now: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::milliseconds(ms_from_now))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn epic_tokens() -> EpicTokens {
    EpicTokens {
        kind: "oauth".to_string(),
        access_token: "acc".to_string(),
        refresh_token: "ref".to_string(),
        expires_at: iso_in(3_600_000),
        account_id: "acct1".to_string(),
        ..EpicTokens::default()
    }
}

fn account_tokens(tokens: &EpicTokens) -> AccountTokens {
    tokens.to_account_tokens().expect("account tokens")
}

fn tokens() -> AccountTokens {
    account_tokens(&epic_tokens())
}

fn expired_tokens(ms_ago: i64) -> AccountTokens {
    account_tokens(&EpicTokens {
        expires_at: iso_in(-ms_ago),
        ..epic_tokens()
    })
}

fn page_js(url: &str, js: &str) -> ScriptedPage {
    ScriptedPage {
        url: url.to_string(),
        js: Some(json!(js)),
        ..ScriptedPage::default()
    }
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

/// `new Headers(init.headers).get(name)`.
fn header(init: &RequestInit, name: &str) -> Option<String> {
    init.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// `url.searchParams.get(name)`.
fn query(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "epic:x",
        "source": "epic",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "com.epicgames.launcher://apps/x" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

// describe('epic parsing')

#[test]
fn reads_the_authorization_code_from_the_redirect_json_or_the_legacy_url() {
    assert_eq!(
        parse_redirect_document(
            "{\"redirectUrl\":\"https://localhost/launcher/authorized?code=abc123\",\"authorizationCode\":\"abc123\",\"sid\":\"x\"}"
        )
        .as_deref(),
        Some("abc123")
    );
    assert_eq!(
        parse_redirect_document("<html>https://localhost/launcher/authorized?code=XYZ9</html>")
            .as_deref(),
        Some("XYZ9")
    );
    assert_eq!(
        parse_redirect_document(
            "{\"authorizationCode\":null,\"redirectUrl\":\"https://localhost/launcher/authorized\"}"
        ),
        None
    );
}

#[test]
fn maps_the_token_response_and_keeps_the_previous_refresh_token_when_none_is_returned() {
    let tokens = map_token_response(&token_response(token_body()), None).expect("tokens");
    assert_eq!(tokens.kind, "oauth");
    assert_eq!(tokens.access_token, "acc");
    assert_eq!(tokens.refresh_token, "ref");
    assert_eq!(tokens.account_id, "acct1");
    assert_eq!(tokens.display_name.as_deref(), Some("Jeremy"));
    let again = map_token_response(
        &token_response(
            json!({ "access_token": "acc2", "account_id": "acct1", "expires_in": 100 }),
        ),
        Some(&tokens),
    )
    .expect("tokens");
    assert_eq!(again.refresh_token, "ref");
    let err = map_token_response(
        &token_response(json!({
            "errorCode": "errors.com.epicgames.oauth.corrective_action_required",
            "errorMessage": "nope"
        })),
        None,
    )
    .expect_err("an error answer");
    assert!(err.to_string().contains("nope"));
}

#[test]
fn pre_filters_library_records_and_skips_non_game_catalog_items() {
    let kept: Vec<Option<String>> = filter_library_records(&[
        record("A", "ue", "1"),
        EpicLibraryRecord {
            sandbox_type: Some("PRIVATE".to_string()),
            ..record("B", "ns", "2")
        },
        record("C", "ns", "3"),
    ])
    .into_iter()
    .map(|r| r.app_name)
    .collect();
    assert_eq!(kept, [Some("C".to_string())]);
    assert_eq!(catalog_skip_reason(&fortnite()), None);
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({ "categories": [{ "path": "applications" }, { "path": "mods" }] })
        )))
        .as_deref(),
        Some("mods")
    );
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({ "mainGameItem": { "id": "x" } })
        )))
        .as_deref(),
        Some("add-on of another game")
    );
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({
                "mainGameItem": { "id": "x" },
                "categories": [{ "path": "applications" }, { "path": "addons/launchable" }]
            })
        ))),
        None
    );
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({ "customAttributes": { "ThirdPartyManagedApp": { "value": "The EA App" } } })
        )))
        .as_deref(),
        Some("managed by the EA app")
    );
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({ "customAttributes": { "partnerLinkType": { "value": "ubisoft" } } })
        )))
        .as_deref(),
        Some("managed by Ubisoft Connect")
    );
    assert_eq!(
        catalog_skip_reason(&catalog_item(with(
            fortnite_json(),
            json!({ "categories": [{ "path": "assets" }] })
        )))
        .as_deref(),
        Some("not an application")
    );
}

#[test]
fn maps_a_catalog_item_to_the_provider_ids_trimmed_title_resized_cover_and_release_date() {
    let game = map_catalog_item(&record("AlanWake", "ns", "cat1"), &fortnite());
    assert_eq!(game.external_id, "AlanWake");
    assert_eq!(game.title, "Alan Wake");
    assert_eq!(game.developer.as_deref(), Some("Remedy"));
    assert_eq!(
        game.cover_url.as_deref(),
        Some("https://cdn1.epicgames.com/tall.jpg?w=600&h=900&resize=1")
    );
    assert_eq!(
        game.logo_url.as_deref(),
        Some("https://cdn1.epicgames.com/logo.png")
    );
    assert_eq!(game.release_date.as_deref(), Some("2021-10-05"));
    assert_eq!(
        serde_json::to_value(game.extra.expect("extra")).expect("json"),
        json!({ "epicAppName": "AlanWake", "epicNamespace": "ns", "epicCatalogItemId": "cat1" })
    );
}

// describe('epic account')

#[tokio::test]
async fn exchanges_the_captured_code_for_tokens() {
    let account = create_epic_account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path().ends_with("/oauth/token") {
            answer(token_body())
        } else {
            None
        }
    });
    let win = scripted_window(vec![
        page_js("https://www.epicgames.com/id/login", ""),
        page_js(
            "https://www.epicgames.com/id/api/redirect?clientId=x&responseType=code",
            "{\"authorizationCode\":\"code77\",\"redirectUrl\":\"https://localhost/launcher/authorized?code=code77\"}",
        ),
    ]);
    let result = account
        .sign_in(&win, &context(None))
        .await
        .expect("sign in")
        .expect("tokens");
    let result = EpicTokens::from_account_tokens(&result).expect("epic tokens");
    assert_eq!(result.kind, "oauth");
    assert_eq!(result.access_token, "acc");
    assert_eq!(result.account_id, "acct1");
    let calls = fetch_mock.calls();
    let init = &calls[0].1;
    assert_eq!(
        request_body(Some(init)),
        "grant_type=authorization_code&code=code77&token_type=eg1"
    );
    assert!(header(init, "authorization")
        .expect("authorization")
        .starts_with("basic "));
}

#[tokio::test]
async fn refreshes_only_an_expiring_token_and_returns_null_when_the_refresh_is_rejected() {
    let account = create_epic_account();
    let tokens = tokens();
    assert_eq!(
        account
            .refresh(&tokens, &context(None))
            .await
            .expect("refresh"),
        Some(tokens.clone())
    );
    let expired = expired_tokens(1000);
    let fetch_mock = stub_fetch(|_url: &url::Url, init: &RequestInit| {
        if request_body(Some(init)).contains("grant_type=refresh_token") {
            answer(with(token_body(), json!({ "access_token": "acc2" })))
        } else {
            answer_status(400, json!({ "errorCode": "bad" }))
        }
    });
    let fresh = account
        .refresh(&expired, &context(None))
        .await
        .expect("refresh")
        .expect("fresh tokens");
    assert_eq!(
        EpicTokens::from_account_tokens(&fresh)
            .expect("epic tokens")
            .access_token,
        "acc2"
    );
    assert!(request_body(Some(&fetch_mock.calls()[0].1)).contains("refresh_token=ref"));
    drop(fetch_mock);
    let fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer_status(
            400,
            json!({ "errorCode": "errors.com.epicgames.account.auth_token.invalid_refresh_token" }),
        )
    });
    assert!(account
        .refresh(&expired, &context(None))
        .await
        .expect("refresh")
        .is_none());
    drop(fetch_mock);
    // A 5xx / network failure keeps the credential (rethrown) instead of signing the user out.
    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer_status(503, json!("down")));
    let err = account
        .refresh(&expired, &context(None))
        .await
        .expect_err("the endpoint is down");
    assert!(err.to_string().contains("503"), "{err}");
}

#[tokio::test]
async fn reads_the_code_only_from_epics_own_redirect_document() {
    let account = create_epic_account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| answer(token_body()));
    let forged = scripted_window(vec![page_js(
        "https://evil.example/id/api/redirect?x=1",
        "{\"authorizationCode\":\"ATTACKERCODE\"}",
    )]);
    assert!(account
        .sign_in(&forged, &context(None))
        .await
        .expect("sign in")
        .is_none());
    assert!(is_redirect_page(
        "https://www.epicgames.com/id/api/redirect?clientId=x&responseType=code"
    ));
    assert!(!is_redirect_page("https://evil.example/id/api/redirect"));
    assert!(!is_redirect_page("https://www.epicgames.com/id/login"));
}

#[tokio::test]
async fn fails_the_whole_import_when_a_catalog_batch_fails_instead_of_dropping_its_games() {
    let account = create_epic_account();
    let _fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/library/api/public/items" {
            return answer(json!({
                "responseMetadata": { "nextCursor": null },
                "records": [{ "appName": "AlanWake", "namespace": "ns", "catalogItemId": "cat1" }]
            }));
        }
        if url.path().contains("/bulk/items") {
            return answer_status(502, json!("bad gateway"));
        }
        None
    });
    let err = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect_err("a failed catalog batch");
    assert!(err.to_string().contains("catalog lookup failed"), "{err}");
}

#[tokio::test]
async fn pages_the_library_looks_the_catalog_up_per_namespace_and_adds_play_time() {
    let account = create_epic_account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/library/api/public/items" {
            return if query(url, "cursor").as_deref() == Some("c2") {
                answer(json!({
                    "responseMetadata": { "nextCursor": null },
                    "records": [{ "appName": "Second", "namespace": "ns", "catalogItemId": "cat2" }]
                }))
            } else {
                answer(json!({
                    "responseMetadata": { "nextCursor": "c2" },
                    "records": [
                        { "appName": "AlanWake", "namespace": "ns", "catalogItemId": "cat1" },
                        { "appName": "Engine", "namespace": "ue", "catalogItemId": "u" }
                    ]
                }))
            };
        }
        if url.path().contains("/bulk/items") {
            return answer(json!({
                "cat1": fortnite_json(),
                "cat2": with(
                    fortnite_json(),
                    json!({
                        "id": "cat2",
                        "title": "Second",
                        "categories": [{ "path": "applications" }, { "path": "digitalextras" }]
                    })
                )
            }));
        }
        if url.path().contains("/playtime/") {
            return answer(json!([{ "artifactId": "AlanWake", "totalTime": 5400 }]));
        }
        None
    });
    let owned = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect("owned");
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].external_id, "AlanWake");
    assert_eq!(owned[0].store_playtime_minutes, Some(90));
    let bulk = fetch_mock
        .calls()
        .into_iter()
        .map(|call| call.0)
        .find(|url| url.contains("/bulk/items"))
        .expect("a bulk lookup");
    assert!(
        bulk.contains("/namespace/ns/bulk/items?id=cat1&id=cat2"),
        "{bulk}"
    );
}

#[tokio::test]
async fn reports_an_expired_session_on_401() {
    let account = create_epic_account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer_status(
            401,
            json!({ "errorCode": "errors.com.epicgames.common.authentication.authentication_failed" }),
        )
    });
    let err = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect_err("expired");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

#[test]
fn builds_the_install_uri_only_when_the_launcher_is_installed() {
    let account = create_epic_account();
    let game = game(json!({ "externalId": "AlanWake", "extra": { "epicAppName": "AlanWake" } }));
    assert_eq!(
        serde_json::to_value(account.install_spec(
            &game,
            &ClientInfo {
                installed: true,
                path: Some("C:\\E\\EpicGamesLauncher.exe".to_string()),
                version: None,
            }
        ))
        .expect("spec"),
        json!({ "kind": "uri", "uri": "com.epicgames.launcher://apps/AlanWake?action=install" })
    );
    assert!(account
        .install_spec(
            &game,
            &ClientInfo {
                installed: false,
                ..ClientInfo::default()
            }
        )
        .is_none());
}

// describe('the Launcher sign-in flow')

#[test]
fn opens_the_sign_in_page_without_a_redirect_url_epic_rejects_it_as_redirect_url_is_not_known() {
    assert_eq!(
        EPIC_LOGIN_URL,
        "https://www.epicgames.com/id/login?responseType=code"
    );
    assert!(!EPIC_LOGIN_URL.contains("redirectUrl"));
}

#[test]
fn reads_the_code_from_the_launcher_redirect_address_only() {
    assert_eq!(
        launcher_redirect_code("http://localhost/launcher/authorized?code=abc123DEF").as_deref(),
        Some("abc123DEF")
    );
    assert_eq!(
        launcher_redirect_code("https://localhost/launcher/authorized/?code=XYZ9").as_deref(),
        Some("XYZ9")
    );
    assert_eq!(
        launcher_redirect_code("http://127.0.0.1/launcher/authorized?code=Q1").as_deref(),
        Some("Q1")
    );
    // Look-alikes and bad codes are not trusted.
    assert_eq!(
        launcher_redirect_code("https://evil.example/launcher/authorized?code=abc"),
        None
    );
    assert_eq!(
        launcher_redirect_code("http://localhost.evil.example/launcher/authorized?code=abc"),
        None
    );
    assert_eq!(
        launcher_redirect_code("http://localhost/launcher/other?code=abc"),
        None
    );
    assert_eq!(
        launcher_redirect_code("http://localhost/launcher/authorized?code=a%20b"),
        None
    );
    assert_eq!(
        launcher_redirect_code("http://localhost/launcher/authorized"),
        None
    );
    assert_eq!(launcher_redirect_code("not a url"), None);
}

// Not in the TypeScript tests: `null` entries, which the original read through `?.`.
#[tokio::test]
async fn skips_a_null_catalog_item_and_tolerates_a_null_custom_attribute() {
    let account = create_epic_account();
    let _fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.path() == "/library/api/public/items" {
            return answer(json!({
                "records": [
                    { "appName": "AlanWake", "namespace": "ns", "catalogItemId": "cat1" },
                    { "appName": "Gone", "namespace": "ns", "catalogItemId": "cat2" }
                ]
            }));
        }
        if url.path().contains("/bulk/items") {
            return answer(json!({
                "cat1": with(
                    fortnite_json(),
                    json!({ "customAttributes": { "partnerLinkType": null } })
                ),
                "cat2": null
            }));
        }
        answer(json!([]))
    });
    let owned = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect("owned");
    let ids: Vec<&str> = owned.iter().map(|g| g.external_id.as_str()).collect();
    assert_eq!(ids, ["AlanWake"]);
}

// Not in the TypeScript tests: `toISOString` threw a RangeError for a moment no date can hold.
#[test]
fn a_token_life_no_date_can_hold_is_an_error() {
    let err = map_token_response(
        &token_response(
            json!({ "access_token": "acc", "account_id": "acct1", "expires_in": 1e300 }),
        ),
        None,
    )
    .expect_err("no such date");
    assert_eq!(err.to_string(), "Invalid time value");
}

// Not in the TypeScript tests: a field nothing reads was never looked at, whatever its type.
#[test]
fn a_field_nothing_reads_may_have_any_type() {
    let item = catalog_item(with(
        fortnite_json(),
        json!({
            "id": 7,
            "customAttributes": { "partnerLinkType": { "type": 1, "value": "ubisoft" } }
        }),
    ));
    assert_eq!(
        catalog_skip_reason(&item).as_deref(),
        Some("managed by Ubisoft Connect")
    );
}
