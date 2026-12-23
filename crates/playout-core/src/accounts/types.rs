// Store account contract (docs/ARCHITECTURE.md §4.8, docs/research/store-accounts.md §8). One StoreAccount per store
// implements sign-in capture, token refresh, the owned-library fetch and the install form of a game's launch; the
// AccountsService (mod.rs) owns the token store, the auth window and the merge into the library.
use std::any::Any;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{ClientInfo, Game, OwnedGame, Settings, StoreSourceId};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::i18n::{main_language, t_main};
use crate::logger::Logger;
use crate::scrapers::http::HttpError;

/// Whatever a store needs to call its API again: tokens, ids, capture time. Stored encrypted by the token store and
/// never logged. `kind` tells a store which of its credential paths the record belongs to (Steam: 'web' | 'apikey').
///
/// The other values (TS `[key: string]: string | number | boolean | undefined`) are in `extra`, in the order they
/// were set; a value that is `undefined` in TypeScript is simply absent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountTokens {
    pub kind: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl AccountTokens {
    /// `{ kind }`.
    pub fn new(kind: &str) -> Self {
        AccountTokens {
            kind: kind.to_string(),
            extra: IndexMap::new(),
        }
    }

    /// `{ ...tokens, [key]: value }`.
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.set(key, value);
        self
    }

    /// `tokens[key] = value` (`kind` included).
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        let value = value.into();
        if key == "kind" {
            if let Value::String(kind) = value {
                self.kind = kind;
            }
            return;
        }
        self.extra.insert(key.to_string(), value);
    }

    /// `tokens[key]`; `None` for a value that is not there.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.extra.get(key)
    }

    /// `typeof tokens[key] === 'string' ? tokens[key] : undefined`.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.extra.get(key).and_then(Value::as_str)
    }

    /// A parsed JSON value as tokens: an object with a string `kind` (what the token store accepts), else `None`.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let kind = object.get("kind")?.as_str()?.to_string();
        let extra = object
            .iter()
            .filter(|(key, _)| key.as_str() != "kind")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        Some(AccountTokens { kind, extra })
    }

    /// The tokens as the JSON object the TypeScript kept.
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("kind".to_string(), Value::String(self.kind.clone()));
        for (key, value) in &self.extra {
            object.insert(key.clone(), value.clone());
        }
        Value::Object(object)
    }
}

/// `executeJavaScript` of an [`AuthPageContext`]: runs a script in the page and gives its (JSON) result.
pub type ExecuteJavascript =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

/// What the auth window hands a navigation callback: the current URL and a way to read the rendered document.
#[derive(Clone)]
pub struct AuthPageContext {
    pub url: String,
    /// True for did-finish-load / did-navigate (the document is there), false for will-redirect style events.
    pub loaded: bool,
    execute: ExecuteJavascript,
}

impl AuthPageContext {
    pub fn new(url: impl Into<String>, loaded: bool, execute: ExecuteJavascript) -> Self {
        AuthPageContext {
            url: url.into(),
            loaded,
            execute,
        }
    }

    /// Run a read-only script in the store's page (only documents the store itself rendered are inspected).
    ///
    /// PORT-NOTE: the TS method was generic over the result (an unchecked cast); here the result is the JSON value
    /// and the caller reads what it expects from it.
    pub async fn execute_javascript(&self, script: &str) -> anyhow::Result<Value> {
        (self.execute)(script.to_string()).await
    }
}

impl fmt::Debug for AuthPageContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPageContext")
            .field("url", &self.url)
            .field("loaded", &self.loaded)
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuthRequestDetails {
    pub url: String,
    /// Set for `onBeforeSendHeaders` matches (names lower-cased).
    pub request_headers: Option<IndexMap<String, String>>,
}

/// `onNavigate` of an [`AuthPage`].
pub type OnNavigate<T> =
    Arc<dyn Fn(AuthPageContext) -> BoxFuture<'static, anyhow::Result<Option<T>>> + Send + Sync>;
/// `onRequest` of an [`AuthPage`].
pub type OnRequest<T> = Arc<dyn Fn(&AuthRequestDetails) -> Option<T> + Send + Sync>;

/// One page load in a store's partition. `on_navigate` runs on every navigation / load event and `on_request` on
/// every request matching `request_filter`; the first `Some` value either returns ends the load and resolves `run`.
pub struct AuthPage<T> {
    pub url: String,
    pub user_agent: Option<String>,
    /// Registrable sites (`site_of`) the window may navigate to; a main-frame navigation or popup to any other site
    /// is blocked, so a link in a store page footer cannot turn the sign-in window into a general browser and a page
    /// the store did not render is never read. `None`: no restriction (tests, hidden JSON reads of one URL).
    pub allowed_sites: Option<Vec<String>>,
    /// Give up after this long (default: 10 minutes for a visible window, 20 s for a hidden one).
    pub timeout_ms: Option<u64>,
    pub on_navigate: Option<OnNavigate<T>>,
    /// `session.webRequest` URL patterns (Electron match patterns) that `on_request` wants to see.
    pub request_filter: Option<Vec<String>>,
    pub on_request: Option<OnRequest<T>>,
}

impl<T> Default for AuthPage<T> {
    fn default() -> Self {
        AuthPage {
            url: String::new(),
            user_agent: None,
            allowed_sites: None,
            timeout_ms: None,
            on_navigate: None,
            request_filter: None,
            on_request: None,
        }
    }
}

impl<T> Clone for AuthPage<T> {
    fn clone(&self) -> Self {
        AuthPage {
            url: self.url.clone(),
            user_agent: self.user_agent.clone(),
            allowed_sites: self.allowed_sites.clone(),
            timeout_ms: self.timeout_ms,
            on_navigate: self.on_navigate.clone(),
            request_filter: self.request_filter.clone(),
            on_request: self.on_request.clone(),
        }
    }
}

impl<T> fmt::Debug for AuthPage<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPage")
            .field("url", &self.url)
            .field("user_agent", &self.user_agent)
            .field("allowed_sites", &self.allowed_sites)
            .field("timeout_ms", &self.timeout_ms)
            .field("on_navigate", &self.on_navigate.is_some())
            .field("request_filter", &self.request_filter)
            .field("on_request", &self.on_request.is_some())
            .finish()
    }
}

/// A captured value of any type: what an [`AuthWindow`] implementation carries from a page callback to `run`.
pub type AuthValue = Box<dyn Any + Send>;

impl<T: Send + 'static> AuthPage<T> {
    /// The same page with its captures boxed, for [`AuthWindow::run_erased`].
    pub fn erased(self) -> AuthPage<AuthValue> {
        let on_navigate = self
            .on_navigate
            .map(|on_navigate| -> OnNavigate<AuthValue> {
                Arc::new(move |ctx: AuthPageContext| {
                    let pending = on_navigate(ctx);
                    Box::pin(
                        async move { Ok(pending.await?.map(|value| Box::new(value) as AuthValue)) },
                    )
                })
            });
        let on_request = self.on_request.map(|on_request| -> OnRequest<AuthValue> {
            Arc::new(move |details: &AuthRequestDetails| {
                on_request(details).map(|value| Box::new(value) as AuthValue)
            })
        });
        AuthPage {
            url: self.url,
            user_agent: self.user_agent,
            allowed_sites: self.allowed_sites,
            timeout_ms: self.timeout_ms,
            on_navigate,
            request_filter: self.request_filter,
            on_request,
        }
    }
}

/// A BrowserWindow on `persist:account-<source>`: the visible sign-in window or a hidden loader for refreshes.
///
/// PORT-NOTE: the TS method `run<T>` is generic, which a trait object cannot have. An implementation writes
/// [`AuthWindow::run_erased`] (captures travel boxed); callers use `run`, which is defined on `dyn AuthWindow` and
/// keeps the type.
#[async_trait]
pub trait AuthWindow: Send + Sync {
    /// Resolves with the captured value, or `None` when the window was closed (user) or timed out without one.
    async fn run_erased(&self, page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>>;
}

impl<'a> dyn AuthWindow + 'a {
    /// Resolves with the captured value, or `None` when the window was closed (user) or timed out without one.
    pub async fn run<T: Send + 'static>(&self, page: AuthPage<T>) -> anyhow::Result<Option<T>> {
        match self.run_erased(page.erased()).await? {
            None => Ok(None),
            Some(value) => match value.downcast::<T>() {
                Ok(value) => Ok(Some(*value)),
                Err(_) => Err(anyhow::anyhow!(
                    "auth window returned a value of another type"
                )),
            },
        }
    }
}

/// Services a store may use while refreshing or importing.
#[derive(Clone)]
pub struct AccountContext {
    pub settings: Settings,
    pub log: Logger,
    /// Hidden window on the store's partition for cookie-session re-mints (Steam, Battle.net, EA).
    pub hidden: Arc<dyn AuthWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum InstallSpec {
    #[serde(rename = "uri")]
    Uri { uri: String },
    #[serde(rename = "exec", rename_all = "camelCase")]
    Exec {
        file: String,
        args: Vec<String>,
        /// Spawn only while a process of this name (without .exe) runs; otherwise only `follow_up_uri` is sent
        /// (GOG's installGame command is dropped by a client that is not up yet).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requires_process: Option<String>,
        /// Sent `follow_up_delay_ms` after the spawn (GOG: openGameView once the installGame command landed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up_uri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up_delay_ms: Option<u64>,
    },
}

#[async_trait]
pub trait StoreAccount: Send + Sync {
    fn source(&self) -> StoreSourceId;
    /// Store name as shown to the user ('Steam', 'Epic Games Launcher').
    fn store_name(&self) -> String;
    fn supported(&self) -> bool;
    /// User-facing, when !supported.
    fn reason(&self) -> Option<String> {
        None
    }
    /// Open the store's sign-in page in the auth window and capture the credential; `None` when the user closed it.
    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>>;
    /// Refresh or re-mint the credential. `None` means the store said the session is dead (the service forgets the
    /// credential and the status becomes "not signed in"); a timeout, network failure or 5xx must be an error
    /// (`StoreUnavailableError` or the HttpError itself) so the service keeps the credential and retries later.
    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>>;
    async fn display_name(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>>;
    async fn fetch_owned(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>>;
    /// The install form of the game's launch: a protocol URI or a client command line; `None` when the game cannot
    /// be installed through the client (then `install_error` says why).
    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec>;
    /// User-facing reason for a `None` `install_spec`; `None` when the store has no text of its own (TS: the
    /// method is absent).
    fn install_error(&self, _game: &Game, _client: &ClientInfo) -> Option<String> {
        None
    }
    /// Progress line while the tracker is in `starting` ("Confirm the install in Steam").
    fn confirm_message(&self) -> String;
}

/// Raised by a store when the API answered 401/403: the service drops the session and shows the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SessionExpiredError {
    pub message: String,
}

impl SessionExpiredError {
    pub fn new(store: &str) -> Self {
        SessionExpiredError {
            message: t_main(
                "mainAccounts.sessionExpiredStore",
                Some(&translate_vars! { "store" => store }),
            ),
        }
    }
}

/// Raised by a store when it could not be reached or did not answer in time (offline, outage, hidden-window
/// timeout): the credential is kept, the row shows "Could not reach <Store>" and the next import tries again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct StoreUnavailableError {
    pub message: String,
    /// What went wrong, without the "Could not reach" frame ('the store page did not load').
    pub detail: Option<String>,
}

impl StoreUnavailableError {
    pub fn new(store: &str, detail: Option<&str>) -> Self {
        // `detail ? … : …`: an empty detail is none.
        let detail = detail.filter(|detail| !detail.is_empty());
        let message = match detail {
            Some(detail) => t_main(
                "mainAccounts.couldNotReachWhy",
                Some(&translate_vars! { "store" => store, "detail" => detail }),
            ),
            None => t_main(
                "mainAccounts.couldNotReach",
                Some(&translate_vars! { "store" => store }),
            ),
        };
        StoreUnavailableError {
            message,
            detail: detail.map(str::to_string),
        }
    }
}

/// The side of an import failure that is the store's (see [`StoreFailure`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StoreFailureKind {
    #[serde(rename = "server")]
    Server,
    #[serde(rename = "rate-limit")]
    RateLimit,
    #[serde(rename = "timeout")]
    Timeout,
    #[serde(rename = "network")]
    Network,
}

impl StoreFailureKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            StoreFailureKind::Server => "server",
            StoreFailureKind::RateLimit => "rate-limit",
            StoreFailureKind::Timeout => "timeout",
            StoreFailureKind::Network => "network",
        }
    }
}

impl fmt::Display for StoreFailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoreFailureKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "server" => Ok(StoreFailureKind::Server),
            "rate-limit" => Ok(StoreFailureKind::RateLimit),
            "timeout" => Ok(StoreFailureKind::Timeout),
            "network" => Ok(StoreFailureKind::Network),
            other => Err(anyhow::anyhow!("unknown StoreFailureKind: {other}")),
        }
    }
}

/// A failure on the store's side of an import, as opposed to an expired session (SessionExpiredError) or a fault
/// in PlayOut itself (a bad answer it could not read, a bug, a disk error):
/// - `server`: the store's API answered HTTP 5xx: the store is having an outage.
/// - `rate-limit`: the store answered HTTP 429.
/// - `timeout`: no answer in time (the store may be overloaded, or the connection may be slow).
/// - `network`: the store could not be reached at all (offline, DNS, connection reset): may well be local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreFailure {
    pub kind: StoreFailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    /// Short technical detail for the message ('ECONNRESET', 'the store page did not load').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl StoreFailure {
    /// `{ kind }`.
    pub fn of(kind: StoreFailureKind) -> Self {
        StoreFailure {
            kind,
            status: None,
            status_text: None,
            detail: None,
        }
    }
}

// `(?-u:\b)` here and in SECRET_SCHEME: a JavaScript `\b` only knows ASCII word characters.
static NETWORK_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?-u:\b)(fetch failed|ECONNRESET|ECONNREFUSED|ENOTFOUND|ETIMEDOUT|EAI_AGAIN|ENETUNREACH|EHOSTUNREACH|ECONNABORTED|UND_ERR_[A-Z_]+|socket hang up|other side closed)(?-u:\b)",
    )
    .expect("NETWORK_ERROR regex")
});
static TIMED_OUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"request timed out after (\d+) ms").expect("TIMED_OUT regex"));
static NETWORK_DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"network error: ([^(]+?)\s*\(").expect("NETWORK_DETAIL regex"));

/// Common reason phrases, for a status whose response carried none (HTTP/2 sends no reason phrase).
fn status_text_of(status: u16) -> Option<&'static str> {
    match status {
        429 => Some("Too Many Requests"),
        500 => Some("Internal Server Error"),
        502 => Some("Bad Gateway"),
        503 => Some("Service Unavailable"),
        504 => Some("Gateway Timeout"),
        _ => None,
    }
}

/// Classify an import error as a store-side failure; `None` for everything else (auth, PlayOut's own errors). Only
/// transport failures count: HTTP 5xx / 429, timeouts and network errors. A wrapping error (Epic's "catalog lookup
/// failed") is classified by its cause. A `StoreUnavailableError` is not: it is raised when the store answered in a
/// shape PlayOut did not expect (a GraphQL error, no owned list) or a hidden page did not give what PlayOut reads,
/// so the store may well have been reached and the service keeps its neutral "Could not reach <Store>" text, no
/// retry.
pub fn classify_store_failure(err: &anyhow::Error) -> Option<StoreFailure> {
    // The error and its causes, outermost first (TS: `err`, `err.cause`, ... five deep at most).
    for current in err.chain().take(5) {
        if current.downcast_ref::<SessionExpiredError>().is_some()
            || current.downcast_ref::<StoreUnavailableError>().is_some()
        {
            return None;
        }
        if let Some(failure) = classify_one(current) {
            return Some(failure);
        }
    }
    None
}

fn classify_one(err: &(dyn std::error::Error + 'static)) -> Option<StoreFailure> {
    if let Some(http) = err.downcast_ref::<HttpError>() {
        let status = http.status as u16;
        let status_text = http
            .status_text
            .clone()
            .or_else(|| status_text_of(status).map(str::to_string));
        if status == 429 {
            return Some(StoreFailure {
                status: Some(429),
                status_text,
                ..StoreFailure::of(StoreFailureKind::RateLimit)
            });
        }
        if (500..=599).contains(&status) {
            return Some(StoreFailure {
                status: Some(status),
                status_text,
                ..StoreFailure::of(StoreFailureKind::Server)
            });
        }
        if status == 0 {
            let message = http.to_string();
            if let Some(timed_out) = TIMED_OUT.captures(&message) {
                // `Math.round(Number(ms) / 1000)`.
                let seconds = (timed_out[1].parse::<f64>().unwrap_or(0.0) / 1000.0 + 0.5).floor();
                return Some(StoreFailure {
                    detail: Some(t_main(
                        "mainAccounts.failure.noAnswerAfter",
                        Some(&translate_vars! { "seconds" => seconds }),
                    )),
                    ..StoreFailure::of(StoreFailureKind::Timeout)
                });
            }
            if let Some(network) = NETWORK_DETAIL.captures(&message) {
                return Some(StoreFailure {
                    detail: Some(network[1].trim().to_string()),
                    ..StoreFailure::of(StoreFailureKind::Network)
                });
            }
        }
        return None;
    }
    // `err.name === 'TimeoutError'` (an aborted fetch): here a tokio time-out or the HTTP client's own.
    if err.downcast_ref::<tokio::time::error::Elapsed>().is_some() {
        return Some(StoreFailure::of(StoreFailureKind::Timeout));
    }
    let transport = err.downcast_ref::<reqwest::Error>();
    if transport.is_some_and(reqwest::Error::is_timeout) {
        return Some(StoreFailure::of(StoreFailureKind::Timeout));
    }
    let message = err.to_string();
    if let Some(found) = NETWORK_ERROR.captures(&message) {
        return Some(StoreFailure {
            detail: Some(found[1].to_string()),
            ..StoreFailure::of(StoreFailureKind::Network)
        });
    }
    // PORT-NOTE: Node's fetch reports an unreachable host as "fetch failed" (matched above); the HTTP client used
    // here has its own wording, so its connection failures are recognised by kind.
    if transport.is_some_and(reqwest::Error::is_connect) {
        return Some(StoreFailure::of(StoreFailureKind::Network));
    }
    None
}

fn possessive(name: &str) -> String {
    if name.ends_with('s') {
        format!("{name}'")
    } else {
        format!("{name}'s")
    }
}

/// The user-facing text for a store-side failure. `store` is the store's display name ('Steam', 'Epic Games');
/// `retry_in_minutes` is when PlayOut tries again by itself (`None`: no automatic retry is scheduled). Only an HTTP
/// 5xx / 429 that came from the store is blamed on the store outright; an unreachable store may be a local
/// connection problem and the message says so.
pub fn store_failure_message(
    store: &str,
    failure: &StoreFailure,
    retry_in_minutes: Option<u32>,
) -> String {
    let code = failure.status.map(|status| {
        match failure
            .status_text
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            Some(status_text) => format!("HTTP {status} {status_text}"),
            None => format!("HTTP {status}"),
        }
    });
    // Whole sentences. {owner} is the store's possessive in English ("Steam's", "Epic Games'"); in other
    // languages, which say it with their own words around the name, it is the plain name.
    let owner = if main_language() == "en" {
        possessive(store)
    } else {
        store.to_string()
    };
    let detail = failure
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty());
    let vars = translate_vars! {
        "store" => store,
        "owner" => owner,
        "code" => code.unwrap_or_default(),
        "detail" => detail.unwrap_or(""),
    };
    let first = match failure.kind {
        StoreFailureKind::Server => t_main("mainAccounts.failure.server", Some(&vars)),
        StoreFailureKind::RateLimit => t_main("mainAccounts.failure.rateLimit", Some(&vars)),
        StoreFailureKind::Timeout => {
            if detail.is_some() {
                t_main("mainAccounts.failure.timeoutWhy", Some(&vars))
            } else {
                t_main("mainAccounts.failure.timeout", Some(&vars))
            }
        }
        StoreFailureKind::Network => {
            if detail.is_some() {
                t_main("mainAccounts.failure.networkWhy", Some(&vars))
            } else {
                t_main("mainAccounts.failure.network", Some(&vars))
            }
        }
    };
    let next = match retry_in_minutes {
        Some(minutes) => t_main(
            "mainAccounts.failure.retryIn",
            Some(&translate_vars! { "minutes" => minutes }),
        ),
        None => t_main("mainAccounts.failure.importLater", None),
    };
    t_main(
        "mainAccounts.failure.unchanged",
        Some(&translate_vars! { "first" => first, "store" => store, "next" => next }),
    )
}

// JS `(?<![A-Za-z0-9_])` has no counterpart in the `regex` crate: the character before the name (or the start of
// the text) is matched and put back instead. A value always ends at a character that is not part of a name, so two
// matches never need the same character.
static SECRET_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[^A-Za-z0-9_])((?:code|key|apikey|api_key|access_token|refresh_token|token|client_secret|webapi_token|steamLoginSecure|sessionid|authorization)[=:]\s*)[^&\s"',;]+"#,
    )
    .expect("SECRET_PAIR regex")
});
static SECRET_JSON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)("(?:code|key|apikey|api_key|access_token|refresh_token|id_token|token|client_secret|webapi_token|steamLoginSecure|sessionid|authorization)"\s*:\s*")[^"]*"#,
    )
    .expect("SECRET_JSON regex")
});
static SECRET_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(Bearer|XBL3\.0|basic)\s+[A-Za-z0-9._~+/=;-]+")
        .expect("SECRET_SCHEME regex")
});

/// Code / token / cookie values never reach a log line; URLs are masked by `redact_url`, texts by this.
pub fn redact_secrets(text: &str) -> String {
    let text = SECRET_PAIR.replace_all(text, "${1}${2}***");
    let text = SECRET_JSON.replace_all(&text, "${1}***");
    SECRET_SCHEME.replace_all(&text, "${1} ***").into_owned()
}

/// A loggable one-line description of an error; never includes credentials.
pub fn describe_error(err: impl fmt::Display) -> String {
    redact_secrets(&err.to_string())
}
