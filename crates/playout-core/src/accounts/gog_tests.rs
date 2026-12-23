use std::fmt::Write as _;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{ClientInfo, Game};
use serde_json::{json, Value};

use crate::logger::create_logger;
use crate::scrapers::http::RequestInit;

use super::api::HttpError;
use super::gog::{
    code_from_redirect, create_gog_account, gog_image_url, map_gog_products, map_token_response,
    CreateGogAccountOptions, GogAccount, GogProductRow, GogTokenResponse, GogTokens,
};
use super::test_helpers::{
    context, request_body, scripted_window, stub_fetch, FetchAnswer, ScriptedPage,
};
use super::types::{AccountTokens, SessionExpiredError, StoreAccount};

fn products_page(page: u64, total_pages: u64, products: Value) -> Value {
    json!({ "page": page, "totalPages": total_pages, "totalProducts": 3, "products": products })
}

fn token_response(body: Value) -> GogTokenResponse {
    serde_json::from_value(body).expect("a token response")
}

fn rows(value: Value) -> Vec<GogProductRow> {
    serde_json::from_value(value).expect("product rows")
}

fn iso_in(ms_from_now: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::milliseconds(ms_from_now))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn gog_tokens() -> GogTokens {
    GogTokens {
        kind: "oauth".to_string(),
        access_token: "a".to_string(),
        refresh_token: "r".to_string(),
        expires_at: iso_in(3_600_000),
        user_id: "u1".to_string(),
        ..GogTokens::default()
    }
}

fn account_tokens(tokens: &GogTokens) -> AccountTokens {
    tokens.to_account_tokens().expect("account tokens")
}

fn tokens() -> AccountTokens {
    account_tokens(&gog_tokens())
}

fn expired_tokens() -> AccountTokens {
    account_tokens(&GogTokens {
        expires_at: iso_in(-1),
        ..gog_tokens()
    })
}

fn account() -> GogAccount {
    create_gog_account(CreateGogAccountOptions {
        page_delay_ms: Some(0),
    })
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

/// `new URLSearchParams(text).get(name)`.
fn form_value(body: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(body.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `url.searchParams.get(name)`.
fn query(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "gog:x",
        "source": "gog",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "goggalaxy://openGameView/x" },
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

/// Collects the warnings logged on this thread (the TS test replaced `ctx.log.warn`).
struct WarnCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

struct TextVisitor(String);

impl tracing::field::Visit for TextVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for WarnCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut visitor = TextVisitor(String::new());
            event.record(&mut visitor);
            self.lines.lock().push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// describe('gog parsing')

#[test]
fn reads_the_code_from_the_client_redirect_including_odd_hosts() {
    assert_eq!(
        code_from_redirect("https://embed.gog.com/on_login_success?origin=client&code=abc_DEF-1")
            .as_deref(),
        Some("abc_DEF-1")
    );
    assert_eq!(
        code_from_redirect("https://gog.com:80/on_login_success?code=xyz").as_deref(),
        Some("xyz")
    );
    assert_eq!(
        code_from_redirect("https://login.gog.com/auth?client_id=1"),
        None
    );
    assert_eq!(code_from_redirect("not a url"), None);
}

#[test]
fn maps_the_token_response() {
    let tokens = map_token_response(
        &token_response(json!({
            "access_token": "a",
            "refresh_token": "r",
            "expires_in": 3600,
            "user_id": "u1"
        })),
        None,
    )
    .expect("tokens");
    assert_eq!(tokens.kind, "oauth");
    assert_eq!(tokens.access_token, "a");
    assert_eq!(tokens.refresh_token, "r");
    assert_eq!(tokens.user_id, "u1");
    let expires = chrono::DateTime::parse_from_rfc3339(&tokens.expires_at).expect("an ISO date");
    assert!(expires.timestamp_millis() > chrono::Utc::now().timestamp_millis());
    let err = map_token_response(
        &token_response(json!({ "error": "invalid_grant", "error_description": "bad code" })),
        None,
    )
    .expect_err("an error answer");
    assert!(err.to_string().contains("bad code"));
}

#[test]
fn keeps_base_games_only_hidden_ones_included_and_formats_the_statics_image() {
    let owned = map_gog_products(&rows(json!([
        {
            "id": 1207658924,
            "title": "Cyberpunk 2077®",
            "image": "//images-2.gog-statics.com/abc",
            "isGame": true,
            "releaseDate": { "date": "2020-12-10 00:00:00" }
        },
        {
            "id": 2,
            "title": "A movie",
            "image": "//images-2.gog-statics.com/m",
            "isGame": false,
            "isMovie": true
        },
        { "id": 3, "title": "Hidden", "isGame": true, "isHidden": true },
        { "id": 1207658924, "title": "Duplicate", "isGame": true }
    ])));
    assert_eq!(owned.len(), 2);
    assert_eq!(owned[0].external_id, "1207658924");
    assert_eq!(owned[0].title, "Cyberpunk 2077");
    assert_eq!(
        owned[0].cover_url.as_deref(),
        Some("https://images-2.gog-statics.com/abc_glx_vertical_cover.jpg")
    );
    assert_eq!(owned[0].release_date.as_deref(), Some("2020-12-10"));
    assert_eq!(
        serde_json::to_value(owned[0].extra.clone().expect("extra")).expect("json"),
        json!({ "gogProductId": "1207658924", "gogHidden": false })
    );
    // A game hidden on gog.com is imported, flagged for the hidden sync.
    assert_eq!(owned[1].external_id, "3");
    assert_eq!(owned[1].title, "Hidden");
    assert_eq!(
        serde_json::to_value(owned[1].extra.clone().expect("extra")).expect("json"),
        json!({ "gogProductId": "3", "gogHidden": true })
    );
    assert_eq!(gog_image_url(None, "_x"), None);
}

// describe('gog account')

#[tokio::test]
async fn exchanges_the_code_with_the_client_pair() {
    let account = account();
    let fetch_mock = stub_fetch(|url: &url::Url, _init: &RequestInit| {
        if url.host_str() == Some("auth.gog.com") && url.path() == "/token" {
            answer(json!({
                "access_token": "a",
                "refresh_token": "r",
                "expires_in": 3600,
                "user_id": "u1"
            }))
        } else {
            None
        }
    });
    let result = account
        .sign_in(
            &scripted_window(vec![ScriptedPage {
                url: "https://embed.gog.com/on_login_success?origin=client&code=c0de".to_string(),
                loaded: Some(false),
                ..ScriptedPage::default()
            }]),
            &context(None),
        )
        .await
        .expect("sign in")
        .expect("tokens");
    let result = GogTokens::from_account_tokens(&result).expect("gog tokens");
    assert_eq!(result.kind, "oauth");
    assert_eq!(result.user_id, "u1");
    // The code and the client pair travel in the POST body: the URL (which an HttpError would log) carries nothing.
    let calls = fetch_mock.calls();
    let (url, init) = &calls[0];
    assert_eq!(url, "https://auth.gog.com/token");
    let body = request_body(Some(init));
    assert_eq!(
        form_value(&body, "grant_type").as_deref(),
        Some("authorization_code")
    );
    assert_eq!(form_value(&body, "code").as_deref(), Some("c0de"));
    assert_eq!(
        form_value(&body, "client_id").as_deref(),
        Some("46899977096215655")
    );
}

#[tokio::test]
async fn refreshes_an_expired_token_and_returns_null_when_gog_rejects_the_refresh() {
    let account = account();
    let expired = expired_tokens();
    let fetch_mock = stub_fetch(|_url: &url::Url, init: &RequestInit| {
        let body = request_body(Some(init));
        if form_value(&body, "grant_type").as_deref() == Some("refresh_token")
            && form_value(&body, "refresh_token").as_deref() == Some("r")
        {
            answer(json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
                "user_id": "u1"
            }))
        } else {
            answer_status(400, json!({ "error": "invalid_grant" }))
        }
    });
    let fresh = account
        .refresh(&expired, &context(None))
        .await
        .expect("refresh")
        .expect("fresh tokens");
    assert_eq!(
        GogTokens::from_account_tokens(&fresh)
            .expect("gog tokens")
            .access_token,
        "a2"
    );
    drop(fetch_mock);
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        answer_status(400, json!({ "error": "invalid_grant" }))
    });
    assert!(account
        .refresh(&expired, &context(None))
        .await
        .expect("refresh")
        .is_none());
    let tokens = tokens();
    assert_eq!(
        account
            .refresh(&tokens, &context(None))
            .await
            .expect("refresh"),
        Some(tokens.clone())
    );
}

#[tokio::test]
async fn keeps_the_credential_when_the_token_endpoint_is_down_and_never_logs_the_refresh_token() {
    let account = account();
    let expired = expired_tokens();
    let _fetch_mock =
        stub_fetch(|_url: &url::Url, _init: &RequestInit| answer_status(503, json!("down")));
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let _capture = tracing::subscriber::set_default(WarnCapture {
        lines: lines.clone(),
    });
    let mut ctx = context(None);
    ctx.log = create_logger("accounts-test");
    let err = account
        .refresh(&expired, &ctx)
        .await
        .expect_err("the endpoint is down");
    assert!(err.downcast_ref::<HttpError>().is_some());
    let text = lines.lock().join("\n");
    assert!(
        text.contains("keeping the credential"),
        "the warning was logged: {text}"
    );
    assert!(!text.contains("refresh_token=r"));
    assert!(!text.contains("?refresh_token=") && !text.contains("&refresh_token="));
}

#[tokio::test]
async fn walks_every_page_of_get_filtered_products_with_the_bearer_token() {
    let account = account();
    let fetch_mock = stub_fetch(|url: &url::Url, init: &RequestInit| {
        if url.path() != "/account/getFilteredProducts" {
            return None;
        }
        if header(init, "authorization").as_deref() != Some("Bearer a") {
            return answer_status(302, json!(""));
        }
        let page: u64 = query(url, "page")
            .and_then(|page| page.parse().ok())
            .unwrap_or(0);
        answer(products_page(
            page,
            2,
            if page == 1 {
                json!([
                    { "id": 1, "title": "One", "isGame": true },
                    { "id": 2, "title": "Two", "isGame": true }
                ])
            } else {
                json!([{ "id": 3, "title": "Three", "isGame": true }])
            },
        ))
    });
    let owned = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect("owned");
    let ids: Vec<&str> = owned.iter().map(|g| g.external_id.as_str()).collect();
    assert_eq!(ids, ["1", "2", "3"]);
    assert_eq!(fetch_mock.calls().len(), 2);
}

#[tokio::test]
async fn treats_the_login_redirect_as_an_expired_session() {
    let account = account();
    let _fetch_mock = stub_fetch(|_url: &url::Url, _init: &RequestInit| {
        Some(FetchAnswer {
            status: Some(302),
            body: Some(json!("")),
            headers: Some(
                [(
                    "location".to_string(),
                    "https://www.gog.com/en##openlogin".to_string(),
                )]
                .into_iter()
                .collect(),
            ),
        })
    });
    let err = account
        .fetch_owned(&tokens(), &context(None))
        .await
        .expect_err("expired");
    assert!(err.downcast_ref::<SessionExpiredError>().is_some());
}

#[test]
fn installs_through_the_client_command_with_the_game_view_as_follow_up() {
    let account = account();
    let game =
        game(json!({ "externalId": "1207658924", "extra": { "gogProductId": "1207658924" } }));
    assert_eq!(
        serde_json::to_value(account.install_spec(
            &game,
            &ClientInfo {
                installed: true,
                path: Some("C:\\GOG\\GalaxyClient.exe".to_string()),
                version: None,
            }
        ))
        .expect("spec"),
        json!({
            "kind": "exec",
            "file": "C:\\GOG\\GalaxyClient.exe",
            "args": ["/gameId=1207658924", "/command=installGame"],
            "requiresProcess": "GalaxyClient",
            "followUpUri": "goggalaxy://openGameView/1207658924",
            "followUpDelayMs": 2500
        })
    );
    let missing = ClientInfo {
        installed: false,
        ..ClientInfo::default()
    };
    assert!(account.install_spec(&game, &missing).is_none());
    assert!(account
        .install_error(&game, &missing)
        .expect("install error")
        .contains("offline installer"));
}

// Not in the TypeScript tests: the flags were compared with `=== true` / `=== false`, and a falsy image was none.
#[test]
fn reads_flags_and_images_of_another_type_as_absent() {
    let owned = map_gog_products(&rows(json!([
        { "id": "5", "title": "Five", "image": false, "isGame": 0, "isMovie": 1, "isHidden": 1 }
    ])));
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].external_id, "5");
    assert_eq!(owned[0].cover_url, None);
    assert_eq!(
        serde_json::to_value(owned[0].extra.clone().expect("extra")).expect("json"),
        json!({ "gogProductId": "5", "gogHidden": false })
    );
}
