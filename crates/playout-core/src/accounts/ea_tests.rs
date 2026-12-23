use std::collections::HashMap;
use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use crate::scrapers::http::RequestInit;

use super::ea::{
    create_ea_account, filter_owned_items, map_ea_owned, owned_games_url, ownership_class,
    EaLegacyOffer, EaOwnedItem, EaOwnership,
};
use super::test_helpers::{
    context, request_body, scripted_window, stub_fetch, FetchAnswer, ScriptedPage,
};
use super::types::{
    AccountContext, AccountTokens, AuthRequestDetails, SessionExpiredError, StoreAccount,
    StoreUnavailableError,
};

fn items_json() -> Value {
    json!([
        {
            "id": "i1",
            "originOfferId": "Origin.OFR.50.0002487",
            "product": {
                "name": "A Way Out™",
                "gameSlug": "a-way-out",
                "baseItem": { "gameType": "BASE_GAME" },
                "gameProductUser": { "ownershipMethods": ["PURCHASE"] }
            }
        },
        {
            "id": "i2",
            "originOfferId": "Origin.OFR.50.0001139",
            "product": {
                "name": "The Sims 3",
                "gameSlug": "the-sims-3",
                "baseItem": { "gameType": "BASE_GAME" },
                "gameProductUser": { "ownershipMethods": ["VAULT"] }
            }
        },
        {
            "id": "i3",
            "originOfferId": "Origin.OFR.50.0009",
            "product": { "name": "EA app", "baseItem": { "gameType": "BASE_GAME", "isLauncher": true } }
        },
        {
            "id": "i4",
            "originOfferId": "Origin.OFR.50.0010",
            "product": {
                "name": "Steam thing",
                "gameSlug": "steam-thing",
                "baseItem": { "gameType": "BASE_GAME" },
                "gameProductUser": { "ownershipMethods": ["STEAM"] }
            }
        }
    ])
}

fn items() -> Vec<EaOwnedItem> {
    serde_json::from_value(items_json()).expect("items")
}

fn offers_json() -> Value {
    json!({
        "Origin.OFR.50.0002487": {
            "offerId": "Origin.OFR.50.0002487",
            "contentId": "1028663",
            "installCheckOverride":
                "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Hazelight\\AWayOut\\Install Dir]\\AWayOut.exe",
            "softwareId": "Origin.SFT.50.0000658"
        },
        "Origin.OFR.50.0001139": {
            "offerId": "Origin.OFR.50.0001139",
            "contentId": "55906",
            "installCheckOverride": ""
        },
        "Origin.OFR.50.0010": { "offerId": "Origin.OFR.50.0010", "contentId": "" }
    })
}

fn offers() -> HashMap<String, EaLegacyOffer> {
    serde_json::from_value(offers_json()).expect("offers")
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn page(url: &str) -> ScriptedPage {
    ScriptedPage {
        url: url.to_string(),
        ..ScriptedPage::default()
    }
}

fn hidden_context(pages: Vec<ScriptedPage>) -> AccountContext {
    context(Some(Arc::new(scripted_window(pages))))
}

fn tokens(value: Value) -> AccountTokens {
    serde_json::from_value(value).expect("tokens")
}

fn cookie_tokens() -> AccountTokens {
    tokens(json!({ "kind": "cookie", "signedInAt": "x" }))
}

fn jwt_tokens() -> AccountTokens {
    tokens(json!({ "kind": "cookie", "signedInAt": "x", "token": "jwt" }))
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

/// `init.method === 'POST'`.
fn is_post(init: &RequestInit) -> bool {
    init.method.as_deref() == Some("POST")
}

/// `url.searchParams.get(name)`.
fn query(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn owned_page(next: Value, items: Value) -> Value {
    json!({ "data": { "me": { "ownedGameProducts": { "next": next, "items": items } } } })
}

fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "ea:x",
        "source": "ea",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "origin2://x" },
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

// describe('ea parsing')

#[test]
fn builds_the_persisted_query_url_with_the_documented_variables() {
    let url = url::Url::parse(&owned_games_url("0")).expect("url");
    assert_eq!(
        query(&url, "operationName").as_deref(),
        Some("getPreloadedOwnedGames")
    );
    let variables: Value =
        serde_json::from_str(&query(&url, "variables").expect("variables")).expect("json");
    assert_eq!(variables["isMac"], json!(false));
    assert_eq!(variables["limit"], json!(500));
    assert_eq!(variables["next"], json!("0"));
    assert_eq!(variables["platforms"], json!(["PC"]));
    assert_eq!(
        variables["type"],
        json!(["DIGITAL_FULL_GAME", "PACKAGED_FULL_GAME"])
    );
    let extensions: Value =
        serde_json::from_str(&query(&url, "extensions").expect("extensions")).expect("json");
    assert!(extensions["persistedQuery"]["sha256Hash"]
        .as_str()
        .expect("hash")
        .starts_with("779f1cd1"));
}

#[test]
fn classifies_ownership_and_filters_launchers() {
    assert_eq!(
        ownership_class(Some(&strings(&["PURCHASE"]))),
        EaOwnership::Owned
    );
    assert_eq!(
        ownership_class(Some(&strings(&["XGP_VAULT"]))),
        EaOwnership::Gamepass
    );
    assert_eq!(
        ownership_class(Some(&strings(&["STEAM_SUBSCRIPTION"]))),
        EaOwnership::Eaplay
    );
    let kept: Vec<Option<String>> = filter_owned_items(&items())
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(
        kept,
        [
            Some("i1".to_string()),
            Some("i2".to_string()),
            Some("i4".to_string())
        ]
    );
}

#[test]
fn maps_items_to_content_ids_and_marks_entitlements_the_ea_app_cannot_install() {
    let result = map_ea_owned(&items(), &offers());
    assert_eq!(result.owned.len(), 2);
    let first = &result.owned[0];
    assert_eq!(first.external_id, "1028663");
    assert_eq!(first.title, "A Way Out");
    let extra: &IndexMap<String, Value> = first.extra.as_ref().expect("extra");
    assert_eq!(extra.get("contentId"), Some(&json!("1028663")));
    assert_eq!(
        extra.get("eaOfferId"),
        Some(&json!("Origin.OFR.50.0002487"))
    );
    assert_eq!(
        extra.get("eaSoftwareId"),
        Some(&json!("Origin.SFT.50.0000658"))
    );
    assert_eq!(extra.get("eaSlug"), Some(&json!("a-way-out")));
    assert_eq!(extra.get("eaOwnership"), Some(&json!("owned")));
    assert_eq!(extra.get("eaManagedElsewhere"), None);
    let second = &result.owned[1];
    assert_eq!(second.external_id, "55906");
    let extra = second.extra.as_ref().expect("extra");
    assert_eq!(extra.get("eaOwnership"), Some(&json!("eaplay")));
    assert_eq!(extra.get("eaManagedElsewhere"), Some(&json!(true)));
    assert_eq!(result.skipped, ["Steam thing"]);
}

// describe('ea account')

#[tokio::test]
async fn signs_in_when_the_site_lands_on_its_home_page() {
    let account = create_ea_account();
    let tokens = account
        .sign_in(
            &scripted_window(vec![
                page("https://accounts.ea.com/connect/auth?x"),
                page("https://www.ea.com/"),
            ]),
            &context(None),
        )
        .await
        .expect("sign in")
        .expect("tokens");
    assert_eq!(
        serde_json::to_value(&tokens).expect("json")["kind"],
        json!("cookie")
    );
    assert!(account
        .sign_in(
            &scripted_window(vec![page("https://accounts.ea.com/connect/auth?x")]),
            &context(None),
        )
        .await
        .expect("sign in")
        .is_none());
}

fn request(url: &str, headers: &[(&str, &str)]) -> AuthRequestDetails {
    AuthRequestDetails {
        url: url.to_string(),
        request_headers: Some(
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        ),
    }
}

#[tokio::test]
async fn mints_the_bearer_from_the_spa_request_header_in_a_hidden_window() {
    let account = create_ea_account();
    let hidden = hidden_context(vec![ScriptedPage {
        requests: Some(vec![
            request(
                "https://service-aggregation-layer.juno.ea.com/graphql?operationName=x",
                &[("accept", "*/*")],
            ),
            request(
                "https://service-aggregation-layer.juno.ea.com/graphql?operationName=y",
                &[("authorization", "Bearer jwt.token")],
            ),
        ]),
        ..page("https://www.ea.com/sales/deals")
    }]);
    let fresh = account
        .refresh(&cookie_tokens(), &hidden)
        .await
        .expect("refresh")
        .expect("fresh tokens");
    let fresh = serde_json::to_value(&fresh).expect("json");
    assert_eq!(fresh["kind"], json!("cookie"));
    assert_eq!(fresh["token"], json!("jwt.token"));
    // The page bounced to the sign-in: the session is dead.
    assert!(account
        .refresh(
            &cookie_tokens(),
            &hidden_context(vec![page(
                "https://signin.ea.com/p/web2/login?execution=e1"
            )]),
        )
        .await
        .expect("refresh")
        .is_none());
    // No bearer within the window (offline, slow site): unknown, the credential stays.
    let err = account
        .refresh(
            &cookie_tokens(),
            &hidden_context(vec![page("https://www.ea.com/sales/deals")]),
        )
        .await
        .expect_err("no bearer");
    assert!(err.downcast_ref::<StoreUnavailableError>().is_some());
}

#[tokio::test]
async fn pages_the_owned_list_resolves_legacy_offers_and_reports_unauthenticated() {
    let account = create_ea_account();
    let fetch_mock = stub_fetch(|url: &url::Url, init: &RequestInit| {
        if header(init, "authorization").as_deref() != Some("Bearer jwt") {
            return answer_status(
                401,
                json!({
                    "errors": [{ "message": "Not authenticated.", "extensions": { "code": "UNAUTHENTICATED" } }],
                    "data": null
                }),
            );
        }
        if is_post(init) {
            let body: Value = serde_json::from_str(&request_body(Some(init))).expect("body");
            let offers = offers_json();
            let found: Vec<Value> = body["variables"]["offerIds"]
                .as_array()
                .expect("offer ids")
                .iter()
                .map(|id| {
                    offers
                        .get(id.as_str().expect("an id"))
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect();
            return answer(json!({ "data": { "legacyOffers": found } }));
        }
        let variables: Value =
            serde_json::from_str(&query(url, "variables").expect("variables")).expect("json");
        let all = items_json();
        let all = all.as_array().expect("items");
        if variables["next"] == json!("0") {
            answer(owned_page(json!("2"), json!(all[..2])))
        } else {
            answer(owned_page(Value::Null, json!(all[2..])))
        }
    });
    let owned = account
        .fetch_owned(&jwt_tokens(), &context(None))
        .await
        .expect("owned");
    let ids: Vec<&str> = owned.iter().map(|g| g.external_id.as_str()).collect();
    assert_eq!(ids, ["1028663", "55906"]);
    assert_eq!(fetch_mock.calls().len(), 3);
    let err = account
        .fetch_owned(
            &tokens(json!({ "kind": "cookie", "signedInAt": "x", "token": "expired" })),
            &context(None),
        )
        .await
        .expect_err("expired");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
    let err = account
        .fetch_owned(&cookie_tokens(), &context(None))
        .await
        .expect_err("no token");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

// describe('never reports a failed answer as a shorter library')

fn first_owned_page() -> Value {
    let all = items_json();
    owned_page(Value::Null, json!(all.as_array().expect("items")[..1]))
}

#[tokio::test]
async fn never_reports_a_failed_answer_as_a_shorter_library_rejects_on_owned_list_failures() {
    let account = create_ea_account();
    let cases = [
        (
            "an owned-list GraphQL error",
            json!({ "errors": [{ "message": "boom" }], "data": null }),
        ),
        (
            "an owned list that is absent",
            json!({ "data": { "me": null } }),
        ),
        (
            "an owned page without items",
            owned_page(Value::Null, Value::Null),
        ),
    ];
    for (name, body) in cases {
        let fetch_mock =
            stub_fetch(move |_url: &url::Url, _init: &RequestInit| answer(body.clone()));
        let err = account
            .fetch_owned(&jwt_tokens(), &context(None))
            .await
            .expect_err(name);
        assert!(
            err.downcast_ref::<StoreUnavailableError>().is_some(),
            "{name}: {err}"
        );
        drop(fetch_mock);
    }
}

#[tokio::test]
async fn never_reports_a_failed_answer_as_a_shorter_library_rejects_on_lookup_failures() {
    let account = create_ea_account();
    let cases = [
        ("a failed lookup", answer_status(400, json!({}))),
        (
            "a lookup GraphQL error",
            answer(json!({ "errors": [{ "message": "boom" }], "data": null })),
        ),
        (
            "a lookup with partial errors",
            answer(json!({ "errors": [{}], "data": { "legacyOffers": [] } })),
        ),
        (
            "a lookup with no offers field",
            answer(json!({ "data": {} })),
        ),
        (
            "a lookup with an empty batch",
            answer(json!({ "data": { "legacyOffers": [] } })),
        ),
    ];
    for (name, lookup) in cases {
        let fetch_mock = stub_fetch(move |_url: &url::Url, init: &RequestInit| {
            if is_post(init) {
                lookup.clone()
            } else {
                answer(first_owned_page())
            }
        });
        let result = account.fetch_owned(&jwt_tokens(), &context(None)).await;
        assert!(result.is_err(), "{name}");
        drop(fetch_mock);
    }
}

#[tokio::test]
async fn never_reports_a_failed_answer_as_a_shorter_library_accepts_an_account_that_really_owns_nothing(
) {
    let account = create_ea_account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer(owned_page(Value::Null, json!([])))
    });
    let owned = account
        .fetch_owned(&jwt_tokens(), &context(None))
        .await
        .expect("owned");
    assert!(owned.is_empty());
}

#[tokio::test]
async fn never_reports_a_failed_answer_as_a_shorter_library_treats_unauthenticated_in_a_200_lookup_answer_as_an_expired_session(
) {
    let account = create_ea_account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, init: &RequestInit| {
        if is_post(init) {
            answer(json!({ "errors": [{ "extensions": { "code": "UNAUTHENTICATED" } }] }))
        } else {
            answer(first_owned_page())
        }
    });
    let err = account
        .fetch_owned(&jwt_tokens(), &context(None))
        .await
        .expect_err("expired");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

#[test]
fn installs_through_origin2_unless_the_game_is_managed_elsewhere() {
    let account = create_ea_account();
    let client = ClientInfo {
        installed: true,
        path: Some("C:\\EA\\EALauncher.exe".to_string()),
        version: None,
    };
    assert_eq!(
        serde_json::to_value(account.install_spec(
            &game(json!({ "externalId": "1028663", "extra": { "contentId": "1028663" } })),
            &client
        ))
        .expect("spec"),
        json!({ "kind": "uri", "uri": "origin2://game/launch/?offerIds=1028663" })
    );
    // With the offer id (every account-imported record) the non-launching download form is used, so a stale
    // record of a game the EA app already installed cannot start it.
    assert_eq!(
        serde_json::to_value(account.install_spec(
            &game(json!({
                "externalId": "1028663",
                "extra": { "contentId": "1028663", "eaOfferId": "Origin.OFR.50.0001139" }
            })),
            &client
        ))
        .expect("spec"),
        json!({ "kind": "uri", "uri": "origin2://game/download?offerId=Origin.OFR.50.0001139" })
    );
    let managed = game(json!({
        "externalId": "55906",
        "extra": { "contentId": "55906", "eaManagedElsewhere": true }
    }));
    assert!(account.install_spec(&managed, &client).is_none());
    assert!(account
        .install_error(&managed, &client)
        .expect("install error")
        .contains("another store"));
    assert!(account
        .install_spec(
            &game(json!({ "externalId": "path:abc", "extra": {} })),
            &client
        )
        .is_none());
}

// Not in the TypeScript tests: `Array.isArray(items)` also turned away an answer whose list is something else.
#[tokio::test]
async fn an_owned_page_whose_items_are_no_list_is_an_unavailable_store() {
    let account = create_ea_account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer(owned_page(Value::Null, json!({ "0": {} })))
    });
    let err = account
        .fetch_owned(&jwt_tokens(), &context(None))
        .await
        .expect_err("no list");
    assert!(err.downcast_ref::<StoreUnavailableError>().is_some());
}
