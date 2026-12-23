// HTTP helpers shared by the store importers: JSON calls with the project's retry/timeout rules, auth failures
// turned into `SessionExpiredError`, and a hidden-window JSON read for cookie-session APIs (Battle.net).
use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;

use indexmap::IndexMap;
use playout_shared::translate_vars;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::i18n::t_main;
use crate::logger::Logger;
use crate::scrapers::http::{http_json, http_text, HttpAttempt, HttpOptions, RequestInit};
use crate::util::text::js_trim;

use super::types::{
    describe_error, AccountTokens, AuthPage, AuthPageContext, AuthWindow, OnNavigate,
    SessionExpiredError, StoreUnavailableError,
};

pub use crate::scrapers::http::{redact_url, HttpError};

/// The per-attempt hook of a call (the owned-import trace log).
pub type OnAttempt = Arc<dyn Fn(&HttpAttempt) + Send + Sync>;

#[derive(Clone, Default)]
pub struct ApiCallOptions {
    /// The store name for the SessionExpiredError message.
    pub store: String,
    /// HTTP statuses that mean "the credential is dead" (default 401 and 403).
    pub auth_statuses: Option<Vec<u16>>,
    pub timeout_ms: Option<u64>,
    /// Extra attempts for 429/5xx and network errors (default 2; 3 inside an owned-library import).
    pub retries: Option<u32>,
    /// Fixed waits before each retry (default: 0.5 s exponential; 2 s, 6 s, 15 s inside an owned-library import).
    pub delays_ms: Option<Vec<u64>>,
    /// Per-attempt hook (the owned-import trace log).
    pub on_attempt: Option<OnAttempt>,
    /// Receives the retry lines ("HTTP 502 for ...; retry 1/3 in 2000 ms").
    pub log: Option<Logger>,
}

impl ApiCallOptions {
    /// `{ store }`: every other rule at its default.
    pub fn store(store: &str) -> Self {
        Self {
            store: store.to_string(),
            ..Self::default()
        }
    }

    /// `{ store, authStatuses }`.
    pub fn with_auth_statuses(store: &str, auth_statuses: &[u16]) -> Self {
        Self {
            store: store.to_string(),
            auth_statuses: Some(auth_statuses.to_vec()),
            ..Self::default()
        }
    }

    /// `{ ...options, ...OPTIONAL_CALL_RETRY }`.
    pub fn optional_call(mut self) -> Self {
        self.retries = Some(OPTIONAL_CALL_RETRY.retries);
        self.delays_ms = Some(OPTIONAL_CALL_RETRY.delays_ms.to_vec());
        self
    }
}

/// Retry rules for the owned-library fetch of a store: a store API that answers 5xx / 429 is usually having a bad
/// minute, so the import waits longer between attempts than the 0.5 s / 1 s scraper default before giving up.
pub const OWNED_IMPORT_RETRIES: u32 = 3;
pub const OWNED_IMPORT_DELAYS_MS: [u64; 3] = [2_000, 6_000, 15_000];

/// The `retries` / `delaysMs` pair of an [`ApiCallOptions`] (TS `Pick<ApiCallOptions, 'retries' | 'delaysMs'>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionalCallRetry {
    pub retries: u32,
    pub delays_ms: &'static [u64],
}

/// Retry rules for an optional call made during an owned import whose failure is swallowed (Epic play time, Xbox
/// user stats): the quick scraper default, so a degraded side endpoint does not hold up a working import.
pub const OPTIONAL_CALL_RETRY: OptionalCallRetry = OptionalCallRetry {
    retries: 2,
    delays_ms: &[500, 1_000],
};

/// What every api_json / api_text call made while a store's owned list is fetched picks up (see `run_owned_import`).
#[derive(Clone, Default)]
pub struct OwnedImportScope {
    pub retries: u32,
    pub delays_ms: Vec<u64>,
    pub on_attempt: Option<OnAttempt>,
    pub log: Option<Logger>,
}

// PORT-NOTE: Node's AsyncLocalStorage is a tokio task-local here: it covers everything awaited inside
// `run_owned_import` (what the store modules do), not tasks spawned from it.
tokio::task_local! {
    static OWNED_IMPORT_SCOPE: OwnedImportScope;
}

/// Run a store's `fetch_owned` with the owned-import retry rules, trace hook and logger applied to each of its API
/// calls, without every store module having to thread them through.
pub async fn run_owned_import<T, F, Fut>(scope: OwnedImportScope, f: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    OWNED_IMPORT_SCOPE
        .scope(scope, async move { f().await })
        .await
}

const DEFAULT_AUTH_STATUSES: [u16; 2] = [401, 403];

fn is_auth_failure(err: &anyhow::Error, statuses: &[u16]) -> bool {
    err.downcast_ref::<HttpError>().is_some_and(|http| {
        statuses
            .iter()
            .any(|status| i64::from(*status) == http.status as i64)
    })
}

fn http_options(options: &ApiCallOptions) -> HttpOptions {
    let scope = OWNED_IMPORT_SCOPE.try_with(|scope| scope.clone()).ok();
    HttpOptions {
        timeout_ms: Some(options.timeout_ms.unwrap_or(20_000)),
        retries: Some(
            options
                .retries
                .or(scope.as_ref().map(|s| s.retries))
                .unwrap_or(2),
        ),
        delays_ms: options
            .delays_ms
            .clone()
            .or_else(|| scope.as_ref().map(|s| s.delays_ms.clone())),
        on_attempt: options
            .on_attempt
            .clone()
            .or_else(|| scope.as_ref().and_then(|s| s.on_attempt.clone())),
        log: options
            .log
            .clone()
            .or_else(|| scope.as_ref().and_then(|s| s.log.clone())),
        ..HttpOptions::default()
    }
}

fn auth_statuses(options: &ApiCallOptions) -> &[u16] {
    options
        .auth_statuses
        .as_deref()
        .unwrap_or(&DEFAULT_AUTH_STATUSES)
}

/// GET/POST JSON; a 401/403 (or `auth_statuses`) answer becomes a SessionExpiredError the service understands.
pub async fn api_json<T: DeserializeOwned + 'static>(
    url: &str,
    init: RequestInit,
    options: ApiCallOptions,
) -> anyhow::Result<T> {
    match http_json::<T>(url, init, http_options(&options)).await {
        Ok(value) => Ok(value),
        Err(err) => {
            if is_auth_failure(&err, auth_statuses(&options)) {
                return Err(SessionExpiredError::new(&options.store).into());
            }
            Err(err)
        }
    }
}

/// Like api_json for endpoints whose success body is text (or whose error body matters).
pub async fn api_text(
    url: &str,
    init: RequestInit,
    options: ApiCallOptions,
) -> anyhow::Result<String> {
    match http_text(url, init, http_options(&options)).await {
        Ok(text) => Ok(text),
        Err(err) => {
            if is_auth_failure(&err, auth_statuses(&options)) {
                return Err(SessionExpiredError::new(&options.store).into());
            }
            Err(err)
        }
    }
}

/// `application/x-www-form-urlencoded` body from a record (`None` values skipped).
pub fn form_body(fields: &[(&str, Option<&str>)]) -> String {
    // URLSearchParams.set: a name given twice keeps its first place and its last value.
    let mut params: IndexMap<&str, &str> = IndexMap::new();
    for (key, value) in fields {
        if let Some(value) = value {
            params.insert(key, value);
        }
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in params {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

/// The `RequestInit` of a store call: `{ method, headers, body }`.
///
/// PORT-NOTE: not in the TypeScript, which wrote the object literal at every call; the store modules build their
/// requests through this one function so the shape of `RequestInit` is named once.
pub(crate) fn request_init(
    method: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> RequestInit {
    RequestInit {
        method: method.map(str::to_string),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: body.map(Into::into),
        ..RequestInit::default()
    }
}

/// `{ ...init, redirect: 'manual' }`: a redirect answer is returned as its status instead of being followed.
pub(crate) fn manual_redirect(mut init: RequestInit) -> RequestInit {
    init.redirect = Some("manual".into());
    init
}

/// A store's own token record as the service's `AccountTokens` (TS: a structural upcast).
pub(crate) fn to_account_tokens<T: Serialize>(tokens: &T) -> anyhow::Result<AccountTokens> {
    Ok(serde_json::from_value(serde_json::to_value(tokens)?)?)
}

/// `tokens as <Store>Tokens`: the service's record read as the store's own.
pub(crate) fn from_account_tokens<T: DeserializeOwned>(
    tokens: &AccountTokens,
) -> anyhow::Result<T> {
    Ok(serde_json::from_value(serde_json::to_value(tokens)?)?)
}

/// `new Date().toISOString()`.
pub(crate) fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `new Date(Date.now() + seconds * 1000).toISOString()`: an error (JS: a RangeError) for a moment no date can hold,
/// `seconds` being what a store answered.
pub(crate) fn iso_in_seconds(seconds: f64) -> anyhow::Result<String> {
    // `new Date(ms)` drops the fraction; its last date is 8.64e15 ms after 1970.
    let ms = (chrono::Utc::now().timestamp_millis() as f64 + seconds * 1000.0).trunc();
    let at = if ms.abs() <= 8.64e15 {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
    } else {
        None
    };
    at.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .ok_or_else(|| anyhow::anyhow!("Invalid time value"))
}

/// `Date.parse(text) - Date.now()` in ms; `None` when the text is not a date (JS: NaN, every comparison false).
pub(crate) fn ms_until(iso: &str) -> Option<i64> {
    let at = playout_shared::js_date::date_parse_ms(iso)?;
    Some(at - chrono::Utc::now().timestamp_millis())
}

// The TypeScript never checked a store's answer against its interfaces: a field of another type than declared did no
// harm where nothing read it, or where it was only compared. These readers keep one such field from failing the
// whole answer (and with it the import).

/// A text field; anything that is not a text counts as absent.
pub(crate) fn lenient_text<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => Some(text),
        _ => None,
    })
}

/// A flag that is only compared with `=== true` / `=== false`; anything that is not a boolean counts as absent.
pub(crate) fn lenient_flag<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    Ok(Value::deserialize(deserializer)?.as_bool())
}

/// A count; a numeric text is read as its number (`Math.min` did), anything else counts as absent.
pub(crate) fn lenient_count<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => js_trim(&text).parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    })
}

/// What the hidden JSON read captured.
enum JsonRead {
    Json(Value),
    Dead,
}

/// Read a JSON document the store serves to its own signed-in web pages (Battle.net's `/api/*`) through a hidden
/// window on the store's partition, so the partition's cookies authenticate the request. Only a document on the
/// requested URL's origin is read (a redirect elsewhere counts as a login redirect). Returns `None` when the page
/// did not render JSON (the session is dead) and fails with `StoreUnavailableError` when the window timed out.
///
/// PORT-NOTE: the TypeScript cast the parsed document to `T` unchecked; here a document that is JSON but cannot be
/// read as `T` is an error (the session is not reported dead for it).
pub async fn load_json_via_window<T: DeserializeOwned>(
    hidden: &dyn AuthWindow,
    url: &str,
    store: Option<&str>,
) -> anyhow::Result<Option<T>> {
    let store = match store {
        Some(store) => store.to_string(),
        None => t_main("mainAccounts.unavailable.theStore", None),
    };
    let origin = url::Url::parse(url)?.origin().ascii_serialization();
    let page = AuthPage::<JsonRead> {
        url: url.to_string(),
        timeout_ms: Some(20_000),
        on_navigate: Some(Arc::new(
            move |ctx: AuthPageContext| -> BoxFuture<'static, anyhow::Result<Option<JsonRead>>> {
                let origin = origin.clone();
                Box::pin(async move {
                    if !ctx.loaded {
                        return Ok(None);
                    }
                    if !ctx.url.starts_with(&format!("{origin}/")) && ctx.url != origin {
                        return Ok(Some(JsonRead::Dead));
                    }
                    let text = ctx
                        .execute_javascript("document.body ? document.body.innerText : \"\"")
                        .await?;
                    // `(text ?? '').trim()`.
                    let text = match &text {
                        Value::Null => String::new(),
                        other => js_string(other),
                    };
                    let trimmed = js_trim(&text);
                    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
                        return Ok(Some(JsonRead::Dead));
                    }
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(document) => Ok(Some(JsonRead::Json(document))),
                        Err(_) => Ok(Some(JsonRead::Dead)),
                    }
                })
            },
        )),
        ..AuthPage::default()
    };
    let Some(result) = hidden.run(page).await? else {
        return Err(StoreUnavailableError::new(
            &store,
            Some(&t_main("mainAccounts.unavailable.noAnswer", None)),
        )
        .into());
    };
    match result {
        JsonRead::Dead => Ok(None),
        JsonRead::Json(document) => Ok(Some(serde_json::from_value(document)?)),
    }
}

/// The store's token endpoint failed during a refresh: an authentication answer (SessionExpiredError from
/// `auth_statuses`) means the credential is dead and the refresh returns `None`; anything else (network failure,
/// 429, 5xx) is handed back as the error so the service keeps the credential and retries on the next import.
pub fn refresh_failure<T>(
    err: anyhow::Error,
    store: &str,
    log: &Logger,
) -> anyhow::Result<Option<T>> {
    if err.downcast_ref::<SessionExpiredError>().is_some() {
        log.warn(format!(
            "{store}: token refresh rejected: {}",
            describe_error(&err)
        ));
        return Ok(None);
    }
    log.warn(format!(
        "{store}: token refresh failed, keeping the credential: {}",
        describe_error(&err)
    ));
    Err(err)
}

/// An `on_navigate` that only looks at the address and the `loaded` flag (no script, no await).
pub(crate) fn on_navigate_sync<T: Send + 'static>(
    f: impl Fn(&AuthPageContext) -> Option<T> + Send + Sync + 'static,
) -> OnNavigate<T> {
    Arc::new(
        move |ctx: AuthPageContext| -> BoxFuture<'static, anyhow::Result<Option<T>>> {
            let value = f(&ctx);
            Box::pin(async move { Ok(value) })
        },
    )
}

/// `allowedSites: [...]` of an [`AuthPage`].
pub(crate) fn allowed_sites(sites: &[&str]) -> Option<Vec<String>> {
    Some(sites.iter().map(|site| site.to_string()).collect())
}

/// JavaScript's `String(value)` for the JSON values a store record holds.
pub(crate) fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => match number.as_f64() {
            Some(float) if number.is_f64() => js_number_string(float),
            _ => number.to_string(),
        },
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JavaScript's `String(number)` for the numbers these modules print (whole numbers without a fraction).
pub(crate) fn js_number_string(number: f64) -> String {
    if number.is_nan() {
        "NaN".to_string()
    } else if number.is_infinite() {
        if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_string()
    } else if number.fract() == 0.0 && number.abs() < 1e21 {
        format!("{}", number as i128)
    } else {
        number.to_string()
    }
}

/// JavaScript truthiness of a JSON value.
pub(crate) fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `tMain(key, { store })` and friends, for the store modules.
pub(crate) fn t_store(key: &str, store: &str) -> String {
    t_main(key, Some(&translate_vars! { "store" => store }))
}
