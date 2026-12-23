use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    CredentialCheck, CredentialCheckStatus, CredentialService, IgdbCredentials,
    ScreenscraperCredentials, ServiceCredentials, SteamCredentials, SteamgriddbCredentials,
    ThegamesdbCredentials,
};
use regex::Regex;
use serde_json::{json, Value};

use super::credential_check::test_credentials;
use super::igdb_login::IGDB_LOGIN;
use crate::scrapers::http::{set_fetch_for_tests, FetchError, FetchRequest, FetchResponse};

// Response bodies below are the ones the live services returned to deliberately fake credentials (2026-11-03).

#[derive(Clone)]
struct Call {
    url: url::Url,
    /// Header names in lower case.
    headers: Vec<(String, String)>,
    body: Option<String>,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn param(&self, name: &str) -> Option<String> {
        self.url
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

/// What a route answers: a response, or a `fetch` that throws.
enum Answer {
    Response {
        status: u16,
        body: String,
        content_type: String,
    },
    Throw(FetchError),
}

fn json_status(body: Value, status: u16) -> Answer {
    Answer::Response {
        status,
        body: body.to_string(),
        content_type: "application/json".to_string(),
    }
}

fn json_ok(body: Value) -> Answer {
    json_status(body, 200)
}

fn text_typed(body: &str, status: u16, content_type: &str) -> Answer {
    Answer::Response {
        status,
        body: body.to_string(),
        content_type: content_type.to_string(),
    }
}

fn text(body: &str, status: u16) -> Answer {
    text_typed(body, status, "text/html")
}

/// `throw new TypeError('fetch failed', { cause: { code: 'ENOTFOUND' } })`.
fn network_down() -> Answer {
    Answer::Throw(FetchError {
        message: "fetch failed".to_string(),
        cause_code: Some("ENOTFOUND".to_string()),
        ..Default::default()
    })
}

/// The fetch stub is one for the whole process: the tests of this file run one after the other.
static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `afterEach(() => vi.unstubAllGlobals())`.
struct Unstub<'a> {
    _serial: tokio::sync::MutexGuard<'a, ()>,
}

impl Drop for Unstub<'_> {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

async fn serial() -> Unstub<'static> {
    Unstub {
        _serial: FETCH.lock().await,
    }
}

type Calls = Arc<Mutex<Vec<Call>>>;

fn stub_fetch(route: impl Fn(&Call) -> Answer + Send + Sync + 'static) -> Calls {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let call = Call {
            url: url::Url::parse(&request.url.to_string()).expect("an absolute URL"),
            headers: request
                .headers
                .iter()
                .map(|(name, value)| (name.to_lowercase(), value.to_string()))
                .collect(),
            body: request
                .body
                .as_ref()
                .map(|body| String::from_utf8_lossy(body.as_ref()).into_owned()),
        };
        recorded.lock().push(call.clone());
        let answer = route(&call);
        async move {
            match answer {
                Answer::Response {
                    status,
                    body,
                    content_type,
                } => Ok(FetchResponse {
                    status,
                    headers: vec![("content-type".to_string(), content_type)],
                    body: body.into_bytes(),
                    ..Default::default()
                }),
                Answer::Throw(message) => Err(anyhow::Error::new(message)),
            }
        }
        .boxed()
    })));
    calls
}

fn sgdb(api_key: &str) -> ServiceCredentials {
    ServiceCredentials::Steamgriddb(SteamgriddbCredentials {
        api_key: api_key.to_string(),
    })
}

fn igdb(client_id: &str, client_secret: &str) -> ServiceCredentials {
    ServiceCredentials::Igdb(IgdbCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        changed_at: None,
    })
}

fn screenscraper(
    dev_id: &str,
    dev_password: &str,
    user: &str,
    password: &str,
) -> ServiceCredentials {
    ServiceCredentials::Screenscraper(ScreenscraperCredentials {
        dev_id: dev_id.to_string(),
        dev_password: dev_password.to_string(),
        user: user.to_string(),
        password: password.to_string(),
    })
}

fn tgdb(api_key: &str) -> ServiceCredentials {
    ServiceCredentials::Thegamesdb(ThegamesdbCredentials {
        api_key: api_key.to_string(),
    })
}

fn steam(api_key: &str, steam_id64: &str) -> ServiceCredentials {
    ServiceCredentials::Steam(SteamCredentials {
        api_key: api_key.to_string(),
        steam_id64: steam_id64.to_string(),
    })
}

fn result(status: CredentialCheckStatus, message: &str) -> CredentialCheck {
    CredentialCheck {
        status,
        message: message.to_string(),
    }
}

// --- SteamGridDB --------------------------------------------------------------------------------------------------

fn sgdb_creds() -> ServiceCredentials {
    sgdb(" abc123 ")
}

#[tokio::test]
async fn steamgriddb_accepts_a_key_the_api_answers_with_success() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| {
        json_ok(json!({ "success": true, "data": { "id": 1, "name": "Portal 2" } }))
    });
    assert_eq!(
        test_credentials(CredentialService::Steamgriddb, sgdb_creds()).await,
        result(CredentialCheckStatus::Valid, "SteamGridDB: API key works")
    );
    let calls = calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].header("authorization"), Some("Bearer abc123"));
}

#[tokio::test]
async fn steamgriddb_rejects_a_key_with_steamgriddbs_own_401_and_names_its_reason() {
    let _serial = serial().await;
    stub_fetch(|_| {
        json_status(
            json!({ "success": false, "errors": ["Invalid API key"] }),
            401,
        )
    });
    assert_eq!(
        test_credentials(CredentialService::Steamgriddb, sgdb_creds()).await,
        result(
            CredentialCheckStatus::Invalid,
            "SteamGridDB: API key doesn't work (Invalid API key)"
        )
    );
}

#[tokio::test]
async fn steamgriddb_does_not_blame_the_key_for_a_cloudflare_403_page() {
    let _serial = serial().await;
    stub_fetch(|_| text("<html>Attention Required! | Cloudflare</html>", 403));
    let result = test_credentials(CredentialService::Steamgriddb, sgdb_creds()).await;
    assert_eq!(result.status, CredentialCheckStatus::Unchecked);
}

#[tokio::test]
async fn steamgriddb_reports_a_network_failure_as_unchecked_without_retrying() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| network_down());
    let result = test_credentials(CredentialService::Steamgriddb, sgdb_creds()).await;
    assert_eq!(result.status, CredentialCheckStatus::Unchecked);
    let pattern = Regex::new(r"^SteamGridDB: couldn't check right now \(network error").unwrap();
    assert!(pattern.is_match(&result.message), "{}", result.message);
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn steamgriddb_reports_a_503_as_unchecked_without_retrying() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| text("busy", 503));
    assert_eq!(
        test_credentials(CredentialService::Steamgriddb, sgdb_creds())
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn steamgriddb_sends_nothing_for_an_empty_key() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({ "success": true })));
    assert_eq!(
        test_credentials(CredentialService::Steamgriddb, sgdb("  "))
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
    assert_eq!(calls.lock().len(), 0);
}

// --- IGDB ---------------------------------------------------------------------------------------------------------

fn igdb_creds() -> ServiceCredentials {
    igdb("id", "secret")
}

fn twitch_token_route(call: &Call) -> Answer {
    if call.url.path().ends_with("/token") {
        json_ok(json!({ "access_token": "tok", "expires_in": 5000, "token_type": "bearer" }))
    } else {
        text("", 200)
    }
}

/// `vi.waitFor(() => expect(calls).toHaveLength(n))`.
async fn wait_for_calls(calls: &Calls, n: usize) {
    for _ in 0..200 {
        if calls.lock().len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(calls.lock().len(), n);
}

#[tokio::test]
async fn igdb_accepts_credentials_twitch_issues_a_token_for_and_revokes_that_token() {
    let _serial = serial().await;
    let calls = stub_fetch(twitch_token_route);
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb_creds()).await,
        result(
            CredentialCheckStatus::Valid,
            "IGDB: client ID and secret work"
        )
    );
    wait_for_calls(&calls, 2).await;
    let calls = calls.lock();
    assert_eq!(
        calls[0].body.as_deref(),
        Some("client_id=id&client_secret=secret&grant_type=client_credentials")
    );
    assert_eq!(calls[1].url.path(), "/oauth2/revoke");
    assert_eq!(calls[1].body.as_deref(), Some("client_id=id&token=tok"));
}

#[tokio::test]
async fn igdb_lifts_a_remembered_refusal_of_the_same_credentials_when_they_work_and_only_then() {
    let _serial = serial().await;
    let calls = stub_fetch(twitch_token_route);
    IGDB_LOGIN.reject("id", "secret");
    test_credentials(CredentialService::Igdb, igdb("id", "other")).await;
    assert!(IGDB_LOGIN.is_rejected("id", "secret"));
    test_credentials(CredentialService::Igdb, igdb_creds()).await;
    assert!(!IGDB_LOGIN.is_rejected("id", "secret"));
    // Both checks' token revocations are out before the stub changes.
    wait_for_calls(&calls, 4).await;

    set_fetch_for_tests(None);
    stub_fetch(|_| {
        json_status(
            json!({ "status": 403, "message": "invalid client secret" }),
            403,
        )
    });
    IGDB_LOGIN.reject("id", "secret");
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb_creds())
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
    assert!(IGDB_LOGIN.is_rejected("id", "secret"));
    IGDB_LOGIN.clear();
}

#[tokio::test]
async fn igdb_rejects_twitchs_400_invalid_client() {
    let _serial = serial().await;
    stub_fetch(|_| json_status(json!({ "status": 400, "message": "invalid client" }), 400));
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb_creds())
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
}

#[tokio::test]
async fn igdb_rejects_twitchs_403_invalid_client_secret() {
    let _serial = serial().await;
    stub_fetch(|_| {
        json_status(
            json!({ "status": 403, "message": "invalid client secret" }),
            403,
        )
    });
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb_creds())
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
}

#[tokio::test]
async fn igdb_does_not_blame_the_credentials_for_a_non_json_403() {
    let _serial = serial().await;
    stub_fetch(|_| text("<html>blocked</html>", 403));
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb_creds())
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
}

#[tokio::test]
async fn igdb_needs_both_fields() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({ "access_token": "tok" })));
    assert_eq!(
        test_credentials(CredentialService::Igdb, igdb("id", ""))
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
    assert_eq!(calls.lock().len(), 0);
}

// --- ScreenScraper ------------------------------------------------------------------------------------------------

const DEV_ERROR: &str = "Erreur de login : Vérifier vos identifiants développeur !   \n";
const USER_ERROR: &str = "Erreur de login : Vérifier les identifiants utilisateurs !   \n";

fn ss_dev() -> ServiceCredentials {
    screenscraper("dev", "devpw", "", "")
}

fn ss_full() -> ServiceCredentials {
    screenscraper("dev", "devpw", "me", " pw ")
}

#[tokio::test]
async fn screenscraper_checks_the_developer_pair_alone_through_ssinfra_infos() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({ "header": {}, "response": { "serveurs": {} } })));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_dev()).await,
        result(
            CredentialCheckStatus::Valid,
            "ScreenScraper: developer ID and password work"
        )
    );
    let calls = calls.lock();
    assert_eq!(calls[0].url.path(), "/api2/ssinfraInfos.php");
    assert_eq!(calls[0].param("devid").as_deref(), Some("dev"));
    assert_eq!(calls[0].param("ssid"), None);
}

#[tokio::test]
async fn screenscraper_rejects_a_developer_pair_accented_403_body() {
    let _serial = serial().await;
    stub_fetch(|_| text_typed(DEV_ERROR, 403, "application/json; charset=utf-8"));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_dev()).await,
        result(
            CredentialCheckStatus::Invalid,
            "ScreenScraper: developer ID or password doesn't work"
        )
    );
}

#[tokio::test]
async fn screenscraper_rejects_a_developer_pair_reported_as_a_plain_text_200() {
    let _serial = serial().await;
    stub_fetch(|_| {
        text_typed(
            "Erreur de login : Verifier vos identifiants developpeur !",
            200,
            "application/json; charset=utf-8",
        )
    });
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_dev())
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
}

#[tokio::test]
async fn screenscraper_checks_all_four_fields_with_one_ssuser_infos_call_password_untrimmed() {
    let _serial = serial().await;
    let calls =
        stub_fetch(|_| json_ok(json!({ "response": { "ssuser": { "id": "me", "niveau": "1" } } })));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full()).await,
        result(
            CredentialCheckStatus::Valid,
            "ScreenScraper: login and developer credentials work"
        )
    );
    let calls = calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url.path(), "/api2/ssuserInfos.php");
    assert_eq!(calls[0].param("sspassword").as_deref(), Some(" pw "));
}

#[tokio::test]
async fn screenscraper_rejects_a_level_0_account_as_a_wrong_login() {
    let _serial = serial().await;
    stub_fetch(|_| json_ok(json!({ "response": { "ssuser": { "id": "me", "niveau": "0" } } })));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full()).await,
        result(
            CredentialCheckStatus::Invalid,
            "ScreenScraper: user name or password doesn't work"
        )
    );
}

#[tokio::test]
async fn screenscraper_tells_a_wrong_user_login_from_a_wrong_developer_pair_with_a_second_call() {
    let _serial = serial().await;
    let calls = stub_fetch(|call| {
        if call.url.path().ends_with("ssuserInfos.php") {
            text(USER_ERROR, 403)
        } else {
            json_ok(json!({ "response": { "serveurs": {} } }))
        }
    });
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full()).await,
        result(
            CredentialCheckStatus::Invalid,
            "ScreenScraper: user name or password doesn't work"
        )
    );
    let paths: Vec<String> = calls
        .lock()
        .iter()
        .map(|c| c.url.path().to_string())
        .collect();
    assert_eq!(paths, ["/api2/ssuserInfos.php", "/api2/ssinfraInfos.php"]);
}

#[tokio::test]
async fn screenscraper_blames_the_developer_pair_when_ssinfra_infos_rejects_it_too() {
    let _serial = serial().await;
    stub_fetch(|call| {
        if call.url.path().ends_with("ssuserInfos.php") {
            text(USER_ERROR, 403)
        } else {
            text(DEV_ERROR, 403)
        }
    });
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full())
            .await
            .message,
        "ScreenScraper: developer ID or password doesn't work"
    );
}

#[tokio::test]
async fn screenscraper_does_not_blame_the_login_when_the_api_is_closed_401_or_out_of_quota_430() {
    let _serial = serial().await;
    stub_fetch(|_| text("API closed for non-members", 401));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full())
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
    stub_fetch(|_| text("quota", 430));
    assert_eq!(
        test_credentials(CredentialService::Screenscraper, ss_full())
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
}

#[tokio::test]
async fn screenscraper_asks_for_the_developer_pair_before_sending_anything() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({})));
    let result = test_credentials(
        CredentialService::Screenscraper,
        screenscraper("", "", "me", " pw "),
    )
    .await;
    assert_eq!(result.status, CredentialCheckStatus::Unchecked);
    assert!(
        result.message.contains("developer ID and password"),
        "{}",
        result.message
    );
    assert_eq!(calls.lock().len(), 0);
}

// --- TheGamesDB ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn thegamesdb_accepts_a_key_and_reports_the_allowance_left() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| {
        json_ok(json!({
            "code": 200,
            "status": "Success",
            "data": {},
            "remaining_monthly_allowance": 2990,
            "extra_allowance": 10
        }))
    });
    assert_eq!(
        test_credentials(CredentialService::Thegamesdb, tgdb("k")).await,
        result(
            CredentialCheckStatus::Valid,
            "TheGamesDB: API key works (3000 requests left this month)"
        )
    );
    assert_eq!(calls.lock()[0].param("apikey").as_deref(), Some("k"));
}

#[tokio::test]
async fn thegamesdb_rejects_thegamesdbs_403_invalid_api_key() {
    let _serial = serial().await;
    stub_fetch(|_| {
        json_status(
            json!({
                "code": 403,
                "status": "Invalid API key was provided.",
                "remaining_monthly_allowance": 0,
                "allowance_refresh_timer": 0
            }),
            403,
        )
    });
    assert_eq!(
        test_credentials(CredentialService::Thegamesdb, tgdb("k"))
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
}

#[tokio::test]
async fn thegamesdb_does_not_call_another_403_a_bad_key() {
    let _serial = serial().await;
    stub_fetch(|_| json_status(json!({ "code": 403, "status": "Rate limit reached" }), 403));
    assert_eq!(
        test_credentials(CredentialService::Thegamesdb, tgdb("k"))
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
}

// --- Steam --------------------------------------------------------------------------------------------------------

const DENIED: &str = "<html><head><title>Forbidden</title></head><body><h1>Forbidden</h1>Access is denied. Retrying will not help. Please verify your <pre>key=</pre> parameter.</body></html>";

#[tokio::test]
async fn steam_accepts_the_key_and_the_steam_id64_and_names_the_account() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| {
        json_ok(json!({
            "response": { "players": [{ "steamid": "76561198000000001", "personaname": "Jer" }] }
        }))
    });
    assert_eq!(
        test_credentials(CredentialService::Steam, steam("K", "76561198000000001")).await,
        result(
            CredentialCheckStatus::Valid,
            "Steam: Web API key and SteamID64 work (Jer)"
        )
    );
    assert_eq!(
        calls.lock()[0].param("steamids").as_deref(),
        Some("76561198000000001")
    );
}

#[tokio::test]
async fn steam_checks_the_key_alone_against_a_public_account_before_the_steam_id64_is_entered() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({ "response": { "players": [{ "steamid": "x" }] } })));
    let outcome = test_credentials(CredentialService::Steam, steam("K", "")).await;
    assert_eq!(
        outcome,
        result(
            CredentialCheckStatus::Valid,
            "Steam: Web API key works; enter your SteamID64 too"
        )
    );
    let steamids = calls.lock()[0].param("steamids").unwrap_or_default();
    assert!(Regex::new(r"^[0-9]{17}$").unwrap().is_match(&steamids));
}

#[tokio::test]
async fn steam_says_when_the_key_works_but_the_steam_id64_belongs_to_no_account() {
    let _serial = serial().await;
    stub_fetch(|_| json_ok(json!({ "response": { "players": [] } })));
    assert_eq!(
        test_credentials(CredentialService::Steam, steam("K", "76561198000000001")).await,
        result(
            CredentialCheckStatus::Invalid,
            "Steam: the Web API key works, but no account has that SteamID64"
        )
    );
}

#[tokio::test]
async fn steam_rejects_steams_403_access_is_denied() {
    let _serial = serial().await;
    stub_fetch(|_| text(DENIED, 403));
    assert_eq!(
        test_credentials(CredentialService::Steam, steam("K", ""))
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
}

#[tokio::test]
async fn steam_rejects_a_malformed_steam_id64_without_a_request() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({})));
    assert_eq!(
        test_credentials(CredentialService::Steam, steam("K", "7656abc"))
            .await
            .status,
        CredentialCheckStatus::Invalid
    );
    assert_eq!(calls.lock().len(), 0);
}

#[tokio::test]
async fn steam_reports_steam_maintenance_500_as_unchecked() {
    let _serial = serial().await;
    stub_fetch(|_| text("", 500));
    assert_eq!(
        test_credentials(CredentialService::Steam, steam("K", ""))
            .await
            .status,
        CredentialCheckStatus::Unchecked
    );
}

#[tokio::test]
async fn never_puts_the_credentials_in_a_message() {
    let _serial = serial().await;
    stub_fetch(|_| network_down());
    let secret = "SUPERSECRETKEY123";
    for outcome in [
        test_credentials(CredentialService::Steamgriddb, sgdb(secret)).await,
        test_credentials(CredentialService::Thegamesdb, tgdb(secret)).await,
        test_credentials(CredentialService::Steam, steam(secret, "")).await,
        test_credentials(CredentialService::Igdb, igdb(secret, secret)).await,
        test_credentials(
            CredentialService::Screenscraper,
            screenscraper(secret, secret, secret, secret),
        )
        .await,
    ] {
        assert!(!outcome.message.contains(secret), "{}", outcome.message);
    }
}

// --- review fixes -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn rejects_a_steamgriddb_key_with_a_line_break_or_a_zero_width_space_without_sending_it() {
    let _serial = serial().await;
    let calls = stub_fetch(|_| json_ok(json!({ "success": true })));
    for api_key in ["abc\ndef", "abc\u{200b}", "abc def"] {
        let outcome = test_credentials(CredentialService::Steamgriddb, sgdb(api_key)).await;
        assert_eq!(outcome.status, CredentialCheckStatus::Invalid);
        assert!(!outcome.message.contains("abc"), "{}", outcome.message);
    }
    assert_eq!(calls.lock().len(), 0);
}

#[tokio::test]
async fn never_quotes_an_unexpected_error_which_may_repeat_a_header_value() {
    let _serial = serial().await;
    stub_fetch(|_| {
        Answer::Throw(FetchError {
            message: "Headers.append: \"Bearer SECRETKEY\" is an invalid header value.".to_string(),
            ..Default::default()
        })
    });
    let outcome = test_credentials(CredentialService::Steamgriddb, sgdb("SECRETKEY")).await;
    assert_eq!(outcome.status, CredentialCheckStatus::Unchecked);
    assert!(
        !outcome.message.contains("SECRETKEY"),
        "{}",
        outcome.message
    );
}

#[tokio::test]
async fn does_not_blame_the_screenscraper_login_when_the_developer_re_check_fails() {
    let _serial = serial().await;
    stub_fetch(|call| {
        if call.url.path().ends_with("ssuserInfos.php") {
            text(
                "Erreur de login : Vérifier les identifiants utilisateurs !",
                403,
            )
        } else {
            text("API closed for non-members", 401)
        }
    });
    let outcome = test_credentials(
        CredentialService::Screenscraper,
        screenscraper("d", "p", "me", "x"),
    )
    .await;
    assert_eq!(outcome.status, CredentialCheckStatus::Unchecked);
}
