// Port of src/main/accounts/store-failure.test.ts.
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::api::{
    api_json, run_owned_import, ApiCallOptions, OwnedImportScope, OPTIONAL_CALL_RETRY,
    OWNED_IMPORT_DELAYS_MS, OWNED_IMPORT_RETRIES,
};
use super::import_trace::{describe_for_trace, endpoint_of, format_attempt, strip_url_queries};
use super::test_helpers::{stub_fetch, FetchAnswer};
use super::types::{
    classify_store_failure, store_failure_message, SessionExpiredError, StoreFailure,
    StoreFailureKind, StoreUnavailableError,
};
use crate::logger::create_logger;
use crate::scrapers::http::{HttpAttempt, HttpError, HttpErrorInfo, RequestInit};

const STEAM_URL: &str =
    "https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/?key=ABCDEF123&steamid=7656&access_token=TOK123";

/// `new HttpError(message, { status, statusText, url })`.
fn http_error(message: &str, status: u16, status_text: Option<&str>, url: &str) -> anyhow::Error {
    anyhow::Error::new(HttpError::new(
        message,
        HttpErrorInfo {
            status: status.into(),
            status_text: status_text.map(Into::into),
            url: url.into(),
            ..Default::default()
        },
    ))
}

fn failure(kind: StoreFailureKind) -> StoreFailure {
    StoreFailure::of(kind)
}

/// `new Response(body, { status })` for every request.
fn always(status: u16, body: &str) -> impl Fn(&url::Url, &RequestInit) -> Option<FetchAnswer> {
    let body = body.to_string();
    move |_url: &url::Url, _init: &RequestInit| {
        Some(FetchAnswer {
            status: Some(status),
            body: Some(Value::String(body.clone())),
            ..FetchAnswer::default()
        })
    }
}

// describe('classifyStoreFailure')

#[test]
fn treats_http_5xx_and_429_from_the_store_as_store_side() {
    assert_eq!(
        classify_store_failure(&http_error(
            "HTTP 502 Bad Gateway for x",
            502,
            Some("Bad Gateway"),
            STEAM_URL
        )),
        Some(StoreFailure {
            status: Some(502),
            status_text: Some("Bad Gateway".to_string()),
            ..failure(StoreFailureKind::Server)
        })
    );
    // No reason phrase on the wire (HTTP/2): the common one is filled in.
    assert_eq!(
        classify_store_failure(&http_error("HTTP 503", 503, None, "u")),
        Some(StoreFailure {
            status: Some(503),
            status_text: Some("Service Unavailable".to_string()),
            ..failure(StoreFailureKind::Server)
        })
    );
    assert_eq!(
        classify_store_failure(&http_error("HTTP 429", 429, None, "u")).map(|f| f.kind),
        Some(StoreFailureKind::RateLimit)
    );
}

#[test]
fn treats_timeouts_and_network_errors_as_unreachable_with_the_detail() {
    assert_eq!(
        classify_store_failure(&http_error(
            "request timed out after 20000 ms (https://x)",
            0,
            None,
            "u"
        )),
        Some(StoreFailure {
            detail: Some("no answer after 20 s".to_string()),
            ..failure(StoreFailureKind::Timeout)
        })
    );
    assert_eq!(
        classify_store_failure(&http_error(
            "network error: ECONNRESET (https://x)",
            0,
            None,
            "u"
        )),
        Some(StoreFailure {
            detail: Some("ECONNRESET".to_string()),
            ..failure(StoreFailureKind::Network)
        })
    );
    assert_eq!(
        classify_store_failure(&anyhow::anyhow!("fetch failed")),
        Some(StoreFailure {
            detail: Some("fetch failed".to_string()),
            ..failure(StoreFailureKind::Network)
        })
    );
}

#[test]
fn classifies_a_wrapping_error_by_its_cause_epic_catalog_lookup() {
    // `new Error('Epic catalog lookup failed: something', { cause })`.
    let wrapped = |cause: anyhow::Error| -> anyhow::Error {
        cause.context("Epic catalog lookup failed: something")
    };
    assert_eq!(
        classify_store_failure(&wrapped(http_error(
            "HTTP 502",
            502,
            Some("Bad Gateway"),
            "u"
        ))),
        Some(StoreFailure {
            status: Some(502),
            status_text: Some("Bad Gateway".to_string()),
            ..failure(StoreFailureKind::Server)
        })
    );
    assert_eq!(
        classify_store_failure(&wrapped(http_error(
            "request timed out after 20000 ms (u)",
            0,
            None,
            "u"
        )))
        .map(|f| f.kind),
        Some(StoreFailureKind::Timeout)
    );
    assert_eq!(
        classify_store_failure(&wrapped(http_error("invalid JSON", 200, None, "u"))),
        None
    );
}

#[test]
fn does_not_treat_store_unavailable_error_store_answered_oddly_page_reader_mismatch_as_store_side()
{
    assert_eq!(
        classify_store_failure(&anyhow::Error::new(StoreUnavailableError::new(
            "Steam",
            Some("the store page did not load")
        ))),
        None
    );
    assert_eq!(
        classify_store_failure(&anyhow::Error::new(StoreUnavailableError::new(
            "the EA app site",
            Some("Cannot query field 'originOfferId'")
        ))),
        None
    );
}

#[test]
fn leaves_auth_failures_and_play_out_side_errors_alone() {
    assert_eq!(
        classify_store_failure(&anyhow::Error::new(SessionExpiredError::new("Steam"))),
        None
    );
    assert_eq!(
        classify_store_failure(&http_error("HTTP 401", 401, None, "u")),
        None
    );
    assert_eq!(
        classify_store_failure(&http_error("invalid JSON from x", 200, None, "u")),
        None
    );
    // `new SyntaxError(...)`.
    assert_eq!(
        classify_store_failure(&anyhow::anyhow!("Unexpected token < in JSON")),
        None
    );
    assert_eq!(
        classify_store_failure(&anyhow::anyhow!("EPERM: operation not permitted")),
        None
    );
}

// describe('storeFailureMessage')

#[test]
fn blames_the_store_not_play_out_for_a_502() {
    let text = store_failure_message(
        "Steam",
        &StoreFailure {
            status: Some(502),
            status_text: Some("Bad Gateway".to_string()),
            ..failure(StoreFailureKind::Server)
        },
        Some(10),
    );
    assert_eq!(
        text,
        "Steam's servers are not responding right now (HTTP 502 Bad Gateway). This is a problem on Steam's side, not in PlayOut. Your Steam games are unchanged; PlayOut will try again in 10 minutes."
    );
}

#[test]
fn words_rate_limits_unreachable_stores_and_the_no_retry_case() {
    assert_eq!(
        store_failure_message(
            "Epic Games",
            &StoreFailure {
                status: Some(429),
                status_text: Some("Too Many Requests".to_string()),
                ..failure(StoreFailureKind::RateLimit)
            },
            Some(30),
        ),
        "Epic Games is limiting requests right now (HTTP 429 Too Many Requests). This is on Epic Games' side, not in PlayOut. Your Epic Games games are unchanged; PlayOut will try again in 30 minutes."
    );
    let network = store_failure_message(
        "GOG",
        &StoreFailure {
            detail: Some("ENOTFOUND".to_string()),
            ..failure(StoreFailureKind::Network)
        },
        None,
    );
    assert!(
        network
            .starts_with("Could not reach GOG (ENOTFOUND). Your internet connection may be down"),
        "{network}"
    );
    assert!(!network.contains("not in PlayOut"));
    assert!(
        network.ends_with("Import again later to try once more."),
        "{network}"
    );
    let timeout = store_failure_message("Xbox", &failure(StoreFailureKind::Timeout), Some(10));
    assert!(
        timeout.starts_with(
            "Xbox did not answer in time. Xbox's servers may be overloaded, or your internet connection"
        ),
        "{timeout}"
    );
}

// describe('store-import trace lines')

#[test]
fn drops_the_query_string_and_redacts_keys_and_tokens_in_the_body_excerpt() {
    let line = format_attempt(
        "steam",
        &HttpAttempt {
            url: STEAM_URL.into(),
            method: "GET".into(),
            attempt: 1,
            attempts: 4,
            status: 502,
            status_text: Some("Bad Gateway".into()),
            duration_ms: 312,
            bytes: Some(157),
            retry_after: Some("5".into()),
            error: None,
            body: Some(
                "<html>\n  <b>502</b> key=ABCDEF123 {\"access_token\":\"TOK123\",\"refresh_token\":\"R1\"} Bearer abc.def</html>"
                    .into(),
            ),
            retry_in_ms: Some(5000),
        },
    );
    assert_eq!(
        line,
        r#"steam GET api.steampowered.com/IPlayerService/GetOwnedGames/v1/ attempt 1/4: HTTP 502 Bad Gateway, 312 ms, 157 bytes, retry-after 5, retry in 5000 ms, body: "<html> <b>502</b> key=*** {\"access_token\":\"***\",\"refresh_token\":\"***\"} Bearer ***</html>""#
    );
    assert!(!line.contains("ABCDEF123"));
    assert!(!line.contains("TOK123"));
    assert!(!line.contains("R1"));
    assert_eq!(endpoint_of("not a url?key=1"), "not a url");
}

#[test]
fn describes_a_network_failure() {
    assert_eq!(
        format_attempt(
            "gog",
            &HttpAttempt {
                url: "https://embed.gog.com/user/data/games".into(),
                method: "GET".into(),
                attempt: 4,
                attempts: 4,
                status: 0,
                status_text: None,
                duration_ms: 20001,
                bytes: None,
                retry_after: None,
                error: Some("request timed out after 20000 ms".into()),
                body: None,
                retry_in_ms: None,
            },
        ),
        "gog GET embed.gog.com/user/data/games attempt 4/4: request timed out after 20000 ms, 20001 ms"
    );
}

// describe('runOwnedImport')

/// The scope of the logger whose lines [`LineCollector`] keeps.
const COLLECTED_SCOPE: &str = "store-failure-test";

/// `log: { debug: (m) => lines.push(m) }`. PORT-NOTE: a `Logger` is not an object of functions here, so its debug
/// lines are collected where they go: a `tracing` subscriber set for the test's thread.
struct LineCollector(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct LineFields {
    scope: String,
    message: String,
}

impl tracing::field::Visit for LineFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "scope" {
            self.scope = value.to_string();
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LineCollector {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = LineFields::default();
        event.record(&mut fields);
        if fields.scope == COLLECTED_SCOPE && *event.metadata().level() == tracing::Level::DEBUG {
            self.0.lock().unwrap().push(fields.message);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test(start_paused = true)]
async fn gives_the_owned_fetch_slower_retries_2_s_6_s_15_s_the_trace_hook_and_the_logger() {
    assert_eq!(OWNED_IMPORT_RETRIES, 3);
    assert_eq!(OWNED_IMPORT_DELAYS_MS.to_vec(), vec![2_000, 6_000, 15_000]);
    let fetch_mock = stub_fetch(always(502, "down"));
    let attempts: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let sleeps: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (seen_attempts, seen_sleeps, seen_urls) = (attempts.clone(), sleeps.clone(), urls.clone());
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = create_logger(COLLECTED_SCOPE);
    let _collecting = tracing::subscriber::set_default(LineCollector(lines.clone()));
    let run: anyhow::Result<Value> = run_owned_import(
        OwnedImportScope {
            retries: OWNED_IMPORT_RETRIES,
            delays_ms: OWNED_IMPORT_DELAYS_MS.to_vec(),
            on_attempt: Some(Arc::new(move |a: &HttpAttempt| {
                seen_attempts.lock().unwrap().push(a.attempt as u64);
                seen_urls.lock().unwrap().push(a.url.to_string());
                if let Some(retry_in_ms) = a.retry_in_ms {
                    seen_sleeps.lock().unwrap().push(retry_in_ms as u64);
                }
            })),
            log: Some(log),
        },
        || {
            api_json(
                STEAM_URL,
                Default::default(),
                ApiCallOptions::store("Steam"),
            )
        },
    )
    .await;
    let err = run.expect_err("a 502");
    let http = err.downcast_ref::<HttpError>().expect("an HttpError");
    assert_eq!(http.status as u16, 502);
    assert_eq!(fetch_mock.calls().len(), 4);
    assert_eq!(*attempts.lock().unwrap(), vec![1, 2, 3, 4]);
    assert_eq!(*sleeps.lock().unwrap(), vec![2_000, 6_000, 15_000]);
    assert!(!urls.lock().unwrap().join("\n").contains("ABCDEF123"));
    let lines = lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(!lines.join("\n").contains("ABCDEF123"), "{lines:?}");
}

#[tokio::test(start_paused = true)]
async fn leaves_calls_outside_an_owned_import_on_the_default_retries() {
    let fetch_mock = stub_fetch(always(502, "down"));
    let run: anyhow::Result<Value> = api_json(
        STEAM_URL,
        Default::default(),
        ApiCallOptions::store("Steam"),
    )
    .await;
    assert!(run.is_err());
    assert_eq!(fetch_mock.calls().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn keeps_optional_side_calls_optional_call_retry_on_the_quick_retries_inside_an_owned_import()
{
    assert_eq!(OPTIONAL_CALL_RETRY.retries, 2);
    let fetch_mock = stub_fetch(always(503, "down"));
    let sleeps: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_sleeps = sleeps.clone();
    let run: anyhow::Result<Value> = run_owned_import(
        OwnedImportScope {
            retries: OWNED_IMPORT_RETRIES,
            delays_ms: OWNED_IMPORT_DELAYS_MS.to_vec(),
            on_attempt: Some(Arc::new(move |a: &HttpAttempt| {
                if let Some(retry_in_ms) = a.retry_in_ms {
                    seen_sleeps.lock().unwrap().push(retry_in_ms as u64);
                }
            })),
            log: None,
        },
        || {
            api_json(
                STEAM_URL,
                Default::default(),
                ApiCallOptions::store("Epic Games").optional_call(),
            )
        },
    )
    .await;
    assert!(run.is_err());
    assert_eq!(fetch_mock.calls().len(), 3);
    assert_eq!(*sleeps.lock().unwrap(), vec![500, 1_000]);
}

// describe('trace outcome text')

#[test]
fn drops_the_query_string_steamid_keys_from_urls_in_an_error() {
    let err = http_error(
        &format!(
            "HTTP 502 Bad Gateway for {}",
            STEAM_URL.replace("ABCDEF123", "***")
        ),
        502,
        Some("Bad Gateway"),
        STEAM_URL,
    );
    let text = describe_for_trace(&err);
    assert_eq!(
        text,
        "HTTP 502 Bad Gateway for https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/"
    );
    assert!(!text.contains("steamid="));
    assert!(!text.contains('?'));
    assert_eq!(
        strip_url_queries("network error: ECONNRESET (https://embed.gog.com/a?mediaType=1&page=2)"),
        "network error: ECONNRESET (https://embed.gog.com/a)"
    );
}
