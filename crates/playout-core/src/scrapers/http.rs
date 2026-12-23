// The scrapers' HTTP client: one request function with a timeout, retries with back-off (Retry-After honoured), a
// rate limiter and a concurrency gate, a per-attempt trace hook, and errors whose URLs never show a credential.
//
// PORT-NOTE: the TS called the global `fetch`; here a request goes through `reqwest`, behind one seam
// ([`FetchRequest`] -> [`FetchResponse`]) that the tests replace with `set_fetch_for_tests` (what
// `vi.stubGlobal('fetch')` did).

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::{Captures, Regex};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::achievements::scan_scheduler::date_parse_ms;
use crate::emulator_setup::presets::keys::js_number;
use crate::i18n::t_main;
use crate::logger::Logger;
use playout_shared::translate_vars;

/// Sent on every scraper request so API operators can identify the client.
pub const USER_AGENT: &str = "PlayOut/1.0 (+https://github.com/playout)";

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const DEFAULT_RETRIES: u32 = 3;
const DEFAULT_BACKOFF_MS: u64 = 500;
const MAX_BACKOFF_MS: f64 = 30_000.0;
const BODY_EXCERPT_CHARS: usize = 500;
const RETRY_STATUSES: [u16; 5] = [429, 500, 502, 503, 504];
/// Node's fetch gives a connection 10 s to open, whatever the request's own timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The statuses fetch takes for a redirect (304 is none).
const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// Query parameters that carry credentials; they are masked in every URL that reaches a log or an error message.
static SENSITIVE_PARAMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(y|devid|devpassword|ssid|sspassword|password|apikey|api_key|key|token|access_token|refresh_token|webapi_token|code|authorization|sessionid|steamLoginSecure|client_id|client_secret|secret)$",
    )
    .expect("static regex")
});

static QUERY_PAIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([?&])([^=&]+)=([^&#]*)").expect("static regex"));
static URL_IN_PARENS_AT_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" \(https?://[^)]*\)$").expect("static regex"));
static FOR_URL_AT_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" for https?://\S+$").expect("static regex"));

/// What paces requests (`Pick<RateLimiter, 'take'>`): a token bucket, or anything else to wait on before an attempt.
#[async_trait]
pub trait Limiter: Send + Sync {
    /// Resolves when the next request may go.
    async fn take(&self);
}

/// The per-attempt hook of [`HttpOptions`].
pub type OnAttempt = Arc<dyn Fn(&HttpAttempt) + Send + Sync>;

#[derive(Clone, Default)]
pub struct HttpOptions {
    /// Abort the request after this long (default 20 s).
    pub timeout_ms: Option<u64>,
    /// Extra attempts after the first one for 429 / 5xx responses and network errors (default 3).
    pub retries: Option<u32>,
    /// The HTTP statuses that are retried (default 429, 500, 502, 503, 504). TheGamesDB leaves 429 out: its 429 means
    /// the monthly allowance is used up, and asking again only spends calls.
    pub retry_statuses: Option<Vec<u16>>,
    /// Base of the exponential backoff between attempts (default 500 ms); a Retry-After header can extend it.
    pub backoff_base_ms: Option<u64>,
    /// Fixed waits before each retry (retry 1 waits delays_ms[0], ...; the last value repeats) instead of the
    /// exponential backoff; a Retry-After header can still extend a wait, up to the 30 s cap.
    pub delays_ms: Option<Vec<u64>>,
    /// Called after every attempt (success or failure), for a trace log. A panicking hook is ignored.
    pub on_attempt: Option<OnAttempt>,
    /// Token bucket (or anything else that paces requests) to wait on before every attempt.
    pub limiter: Option<Arc<dyn Limiter>>,
    /// Concurrency gate held for the whole of each attempt (limiter wait, request and body read) and released
    /// during retry back-off, so a service's thread allowance covers both API calls and media downloads.
    pub gate: Option<Arc<Gate>>,
    pub log: Option<Logger>,
}

impl fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpOptions")
            .field("timeout_ms", &self.timeout_ms)
            .field("retries", &self.retries)
            .field("retry_statuses", &self.retry_statuses)
            .field("backoff_base_ms", &self.backoff_base_ms)
            .field("delays_ms", &self.delays_ms)
            .field("on_attempt", &self.on_attempt.is_some())
            .field("limiter", &self.limiter.is_some())
            .field("gate", &self.gate.is_some())
            .field("log", &self.log)
            .finish()
    }
}

/// One request attempt, as `on_attempt` reports it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HttpAttempt {
    /// Request URL with credential parameters masked.
    pub url: String,
    pub method: String,
    /// 1-based attempt number and the most attempts this call makes.
    pub attempt: u32,
    pub attempts: u32,
    /// HTTP status, or 0 for a network failure / timeout.
    pub status: u16,
    pub status_text: Option<String>,
    pub duration_ms: u64,
    /// Response body size in bytes.
    pub bytes: Option<u64>,
    pub retry_after: Option<String>,
    /// Network failure / timeout description.
    pub error: Option<String>,
    /// Up to 500 characters of a non-2xx response body (not redacted: the hook redacts before logging).
    pub body: Option<String>,
    /// The wait before the next attempt, when one follows.
    pub retry_in_ms: Option<u64>,
}

/// The second argument of [`HttpError::new`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HttpErrorInfo {
    pub status: u16,
    pub url: String,
    pub body: Option<String>,
    pub status_text: Option<String>,
    pub retry_after_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct HttpError {
    pub message: String,
    pub status: u16,
    /// HTTP reason phrase ('Bad Gateway'), when the server sent one.
    pub status_text: Option<String>,
    /// Request URL with credential parameters masked.
    pub url: String,
    /// Up to 500 characters of the response body, for callers that inspect API error texts.
    pub body: Option<String>,
    /// The wait the server asked for in a Retry-After header (ms), when it sent one.
    pub retry_after_ms: Option<i64>,
}

impl HttpError {
    pub fn new(message: impl Into<String>, info: HttpErrorInfo) -> Self {
        HttpError {
            message: message.into(),
            status: info.status,
            status_text: info.status_text.filter(|text| !text.is_empty()),
            url: redact_url(&info.url),
            body: info.body,
            retry_after_ms: info.retry_after_ms,
        }
    }
}

/// `URLSearchParams.set` over a list of pairs: the first pair of that name takes the value, later ones of the same
/// name go; a new name is appended.
fn set_pair(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    let mut found = false;
    pairs.retain_mut(|(name, current)| {
        if name != key {
            return true;
        }
        if found {
            return false;
        }
        found = true;
        *current = value.to_string();
        true
    });
    if !found {
        pairs.push((key.to_string(), value.to_string()));
    }
}

/// Mask credential query parameters (devpassword, apikey, ...) so a URL can be logged or shown.
pub fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let mut pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
            let sensitive: Vec<String> = pairs
                .iter()
                .map(|(key, _)| key.clone())
                .filter(|key| SENSITIVE_PARAMS.is_match(key))
                .collect();
            if sensitive.is_empty() {
                return url.to_string();
            }
            let mut done: HashSet<String> = HashSet::new();
            for key in sensitive {
                if done.insert(key.clone()) {
                    set_pair(&mut pairs, &key, "***");
                }
            }
            parsed.query_pairs_mut().clear().extend_pairs(pairs);
            parsed.to_string()
        }
        Err(_) => QUERY_PAIR
            .replace_all(url, |caps: &Captures<'_>| {
                if SENSITIVE_PARAMS.is_match(&caps[2]) {
                    format!("{}{}=***", &caps[1], &caps[2])
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned(),
    }
}

/// A query parameter's value (`string | number | boolean | undefined | null`).
#[derive(Debug, Clone, PartialEq)]
pub enum QueryValue {
    String(String),
    Int(i64),
    Number(f64),
    Bool(bool),
    /// `undefined` / `null`: the parameter is skipped.
    Null,
}

impl QueryValue {
    /// `String(value)`; `None` for a skipped value.
    fn text(&self) -> Option<String> {
        match self {
            QueryValue::String(text) => Some(text.clone()),
            QueryValue::Int(n) => Some(n.to_string()),
            QueryValue::Number(n) => Some(js_number_to_string(*n)),
            QueryValue::Bool(b) => Some(b.to_string()),
            QueryValue::Null => None,
        }
    }
}

/// JavaScript's `String(number)` for the values a query takes (whole numbers print without a fraction).
fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_string()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

impl From<&str> for QueryValue {
    fn from(value: &str) -> Self {
        QueryValue::String(value.to_string())
    }
}
impl From<String> for QueryValue {
    fn from(value: String) -> Self {
        QueryValue::String(value)
    }
}
impl From<&String> for QueryValue {
    fn from(value: &String) -> Self {
        QueryValue::String(value.clone())
    }
}
impl From<bool> for QueryValue {
    fn from(value: bool) -> Self {
        QueryValue::Bool(value)
    }
}
impl From<f64> for QueryValue {
    fn from(value: f64) -> Self {
        QueryValue::Number(value)
    }
}
macro_rules! query_value_from_int {
    ($($t:ty),*) => {
        $(impl From<$t> for QueryValue {
            fn from(value: $t) -> Self {
                QueryValue::Int(value as i64)
            }
        })*
    };
}
query_value_from_int!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);
impl<T: Into<QueryValue>> From<Option<T>> for QueryValue {
    fn from(value: Option<T>) -> Self {
        value.map_or(QueryValue::Null, Into::into)
    }
}

/// Append query parameters to a URL; undefined and null values are skipped.
pub fn build_url(base: &str, params: &[(&str, QueryValue)]) -> anyhow::Result<String> {
    let mut url =
        url::Url::parse(base).map_err(|err| anyhow::anyhow!("Invalid URL: {base} ({err})"))?;
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let mut changed = false;
    for (key, value) in params {
        let Some(text) = value.text() else { continue };
        set_pair(&mut pairs, key, &text);
        changed = true;
    }
    if changed {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    Ok(url.to_string())
}

pub async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token bucket: `per_second` requests per second with up to `burst` immediate ones. Callers are served in order;
/// when the bucket is empty each caller reserves the next free slot, so a queue of N calls completes in N/per_second s.
pub struct RateLimiter {
    per_second: f64,
    burst: f64,
    bucket: Mutex<Bucket>,
}

impl RateLimiter {
    /// PORT-NOTE: the TS constructor threw for a rate that is not positive. Every caller passes constants, so this
    /// panics for one (a programming error) and [`RateLimiter::try_new`] is the fallible form.
    pub fn new(per_second: f64, burst: impl Into<Option<f64>>) -> Self {
        match Self::try_new(per_second, burst) {
            Ok(limiter) => limiter,
            Err(err) => panic!("{err}"),
        }
    }

    pub fn try_new(per_second: f64, burst: impl Into<Option<f64>>) -> anyhow::Result<Self> {
        // `!(perSecond > 0)`: NaN is refused too.
        if per_second.is_nan() || per_second <= 0.0 {
            anyhow::bail!("RateLimiter: perSecond must be positive");
        }
        let burst = burst.into().unwrap_or(1.0).floor();
        let burst = if burst.is_nan() { 1.0 } else { burst.max(1.0) };
        Ok(RateLimiter {
            per_second,
            burst,
            bucket: Mutex::new(Bucket {
                tokens: burst,
                last: Instant::now(),
            }),
        })
    }

    /// Reserves the next slot now (callers are served in the order of their calls) and resolves when it comes.
    pub fn take(&self) -> impl Future<Output = ()> + Send + 'static {
        let wait_ms = {
            let mut bucket = self.bucket.lock();
            let now = Instant::now();
            let elapsed_ms = now.saturating_duration_since(bucket.last).as_secs_f64() * 1000.0;
            bucket.tokens = self
                .burst
                .min(bucket.tokens + (elapsed_ms / 1000.0) * self.per_second);
            bucket.last = now;
            bucket.tokens -= 1.0;
            if bucket.tokens >= 0.0 {
                None
            } else {
                Some(
                    ((-bucket.tokens / self.per_second) * 1000.0)
                        .ceil()
                        .max(0.0) as u64,
                )
            }
        };
        async move {
            if let Some(ms) = wait_ms {
                sleep(ms).await;
            }
        }
    }
}

#[async_trait]
impl Limiter for RateLimiter {
    async fn take(&self) {
        RateLimiter::take(self).await;
    }
}

struct GateState {
    capacity: usize,
    active: usize,
    queue: VecDeque<oneshot::Sender<()>>,
}

/// Limits concurrent requests to a service's thread allowance (ScreenScraper: 1 for non-contributors). Capacity
/// can be raised later (from the account record) and queued callers are served in order.
pub struct Gate {
    state: Mutex<GateState>,
}

/// A slot of a [`Gate`], given back when dropped (the TS `finally`).
struct GateSlot<'a>(&'a Gate);

impl Drop for GateSlot<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A caller waiting in a [`Gate`]'s queue. Dropped while it waits (its future was cancelled), it gives back the slot
/// `drain` may already have reserved for it.
struct GateWaiter<'a> {
    gate: &'a Gate,
    rx: Option<oneshot::Receiver<()>>,
}

impl Drop for GateWaiter<'_> {
    fn drop(&mut self) {
        if let Some(mut rx) = self.rx.take() {
            rx.close();
            if rx.try_recv().is_ok() {
                self.gate.release();
            }
        }
    }
}

impl Gate {
    pub fn new(capacity: usize) -> Self {
        Gate {
            state: Mutex::new(GateState {
                capacity,
                active: 0,
                queue: VecDeque::new(),
            }),
        }
    }

    /// Calls currently holding a slot.
    pub fn running(&self) -> usize {
        self.state.lock().active
    }

    pub fn set_capacity(&self, n: usize) {
        let mut state = self.state.lock();
        state.capacity = n.max(1);
        Self::drain(&mut state);
    }

    pub async fn run<T, F, Fut>(&self, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        // A released waiter already holds its slot (drain reserves it), so only the fast path takes one here.
        let waiting = {
            let mut state = self.state.lock();
            if state.active >= state.capacity {
                let (tx, rx) = oneshot::channel();
                state.queue.push_back(tx);
                Some(rx)
            } else {
                state.active += 1;
                None
            }
        };
        if let Some(rx) = waiting {
            let mut waiter = GateWaiter {
                gate: self,
                rx: Some(rx),
            };
            let reserved = match waiter.rx.as_mut() {
                Some(rx) => rx.await.is_ok(),
                None => false,
            };
            waiter.rx = None;
            if !reserved {
                // The queue lost this caller's entry without serving it (it cannot while the gate lives): the slot
                // released below must still be one that was taken.
                self.state.lock().active += 1;
            }
        }
        let _slot = GateSlot(self);
        f().await
    }

    fn release(&self) {
        let mut state = self.state.lock();
        state.active = state.active.saturating_sub(1);
        Self::drain(&mut state);
    }

    fn drain(state: &mut GateState) {
        while state.active < state.capacity {
            let Some(next) = state.queue.pop_front() else {
                break;
            };
            // A waiter that went away (its future was dropped) takes no slot.
            if next.send(()).is_ok() {
                state.active += 1;
            }
        }
    }
}

/// What a request sends (the `RequestInit` of `fetch`, as far as the scrapers use it).
#[derive(Debug, Clone, Default)]
pub struct RequestInit {
    /// Default: GET.
    pub method: Option<String>,
    pub headers: IndexMap<String, String>,
    pub body: Option<Vec<u8>>,
    /// 'manual': a redirect answer is returned as its status instead of being followed. 'error': a redirect is a
    /// network failure. Anything else follows redirects.
    pub redirect: Option<String>,
    /// The caller's abort signal.
    pub signal: Option<CancellationToken>,
}

/// One request as the transport gets it: header names are lower-case, the defaults (user agent, accept) are in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    /// Upper-case.
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub redirect: Option<String>,
}

impl FetchRequest {
    /// `headers.get(name)`: case-insensitive.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The transport's answer: the status line, the headers and the whole body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    /// HTTP reason phrase, when there is one.
    pub status_text: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchResponse {
    /// `res.ok`: a 2xx status.
    pub fn ok(&self) -> bool {
        (200..=299).contains(&self.status)
    }

    /// `res.headers.get(name)`: case-insensitive; several headers of the name are joined with ", ".
    pub fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.join(", "))
        }
    }
}

/// A failed request as `fetch` reported it: `message` is the error's own text ('fetch failed'), the cause's code
/// ('ECONNREFUSED') or text says why.
#[derive(Debug, Clone, Default, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FetchError {
    pub message: String,
    pub cause_code: Option<String>,
    pub cause_message: Option<String>,
}

/// The transport seam: what sends a [`FetchRequest`].
pub type Fetch =
    Arc<dyn Fn(FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> + Send + Sync>;

#[cfg(test)]
thread_local! {
    // Per thread: every `#[tokio::test]` (current-thread runtime) runs on its own thread, so tests that stub the
    // transport do not see each other's stub.
    static FETCH_FOR_TESTS: std::cell::RefCell<Option<Fetch>> = const { std::cell::RefCell::new(None) };
}

/// Replace the transport for the tests of the calling thread (`vi.stubGlobal('fetch', ...)`); `None` puts the real
/// one back (`vi.unstubAllGlobals()`).
#[cfg(test)]
pub fn set_fetch_for_tests(fetch: Option<Fetch>) {
    FETCH_FOR_TESTS.with(|slot| *slot.borrow_mut() = fetch);
}

fn build_client(follow_redirects: bool) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        .redirect(if follow_redirects {
            // fetch follows up to 20 redirects.
            reqwest::redirect::Policy::limited(20)
        } else {
            reqwest::redirect::Policy::none()
        })
        // As fetch: a redirect's request never names the URL it came from, whose query can carry a credential.
        .referer(false)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())
}

static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| build_client(true));
static CLIENT_NO_REDIRECT: LazyLock<Result<reqwest::Client, String>> =
    LazyLock::new(|| build_client(false));

/// Node's name for a socket's or a name lookup's error; '' for an error it has no name for.
fn socket_error_code(err: &std::io::Error) -> &'static str {
    use std::io::ErrorKind;
    // The lookup of a host name has no kind of its own (WSAHOST_NOT_FOUND, WSANO_DATA, WSATRY_AGAIN on Windows).
    match err.raw_os_error() {
        Some(11001 | 11004) if cfg!(windows) => return "ENOTFOUND",
        Some(11002) if cfg!(windows) => return "EAI_AGAIN",
        _ => {}
    }
    if err
        .to_string()
        .starts_with("failed to lookup address information")
    {
        return "ENOTFOUND";
    }
    match err.kind() {
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::ConnectionAborted => "ECONNABORTED",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::HostUnreachable => "EHOSTUNREACH",
        ErrorKind::NetworkUnreachable => "ENETUNREACH",
        ErrorKind::NetworkDown => "ENETDOWN",
        // The server closed the connection before its answer was complete.
        ErrorKind::UnexpectedEof => "UND_ERR_SOCKET",
        _ => crate::util::fs::error_code(err),
    }
}

/// A reqwest failure as the [`FetchError`] `fetch` would have thrown: Node's error code when the failure has one
/// (`err.cause.code`; accounts/types.rs tells a network failure by it), else the innermost cause's text.
fn fetch_error_of(err: reqwest::Error) -> FetchError {
    let mut cause_code = None;
    let mut cause_message = None;
    let mut source = std::error::Error::source(&err);
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            let code = socket_error_code(io);
            if !code.is_empty() {
                cause_code = Some(code.to_string());
            }
        } else if inner
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
        {
            cause_code = Some("UND_ERR_SOCKET".to_string());
        }
        cause_message = Some(inner.to_string());
        source = inner.source();
    }
    if err.is_connect() && err.is_timeout() {
        cause_code = Some("UND_ERR_CONNECT_TIMEOUT".to_string());
    }
    FetchError {
        message: err.to_string(),
        cause_code,
        cause_message: cause_message.filter(|text| !text.is_empty()),
    }
}

/// The real transport.
async fn default_fetch(request: FetchRequest) -> anyhow::Result<FetchResponse> {
    let no_follow = matches!(request.redirect.as_deref(), Some("manual") | Some("error"));
    let client = if no_follow {
        &*CLIENT_NO_REDIRECT
    } else {
        &*CLIENT
    };
    let client = client.as_ref().map_err(|err| FetchError {
        message: format!("the HTTP client could not start: {err}"),
        ..FetchError::default()
    })?;
    let invalid = |what: &str| FetchError {
        message: format!("invalid {what}"),
        ..FetchError::default()
    };
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .map_err(|_| invalid("request method"))?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &request.headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid("header name"))?;
        let value =
            reqwest::header::HeaderValue::from_str(value).map_err(|_| invalid("header value"))?;
        headers.append(name, value);
    }
    // What Node's fetch adds to every request.
    if !headers.contains_key("accept-language") {
        headers.insert(
            "accept-language",
            reqwest::header::HeaderValue::from_static("*"),
        );
    }
    if !headers.contains_key("sec-fetch-mode") {
        headers.insert(
            "sec-fetch-mode",
            reqwest::header::HeaderValue::from_static("cors"),
        );
    }
    let mut builder = client.request(method, &request.url).headers(headers);
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    let response = builder.send().await.map_err(fetch_error_of)?;
    let status = response.status();
    if request.redirect.as_deref() == Some("error") && REDIRECT_STATUSES.contains(&status.as_u16())
    {
        return Err(FetchError {
            message: "fetch failed".to_string(),
            cause_message: Some("unexpected redirect".to_string()),
            ..FetchError::default()
        }
        .into());
    }
    // `res.statusText`: hyper keeps the server's own phrase only where it is not the status's standard one.
    let status_text = match response.extensions().get::<hyper::ext::ReasonPhrase>() {
        Some(phrase) => Some(String::from_utf8_lossy(phrase.as_bytes()).into_owned()),
        None => status.canonical_reason().map(str::to_string),
    };
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = response.bytes().await.map_err(fetch_error_of)?.to_vec();
    Ok(FetchResponse {
        status: status.as_u16(),
        status_text,
        headers,
        body,
    })
}

async fn fetch(request: FetchRequest) -> anyhow::Result<FetchResponse> {
    #[cfg(test)]
    {
        let stub = FETCH_FOR_TESTS.with(|slot| slot.borrow().clone());
        if let Some(stub) = stub {
            return stub(request).await;
        }
    }
    default_fetch(request).await
}

struct RawResponse {
    status: u16,
    data: Vec<u8>,
    content_type: Option<String>,
}

/// UTF-8 decode that drops a leading BOM, as Response.text() does.
fn decode_text(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string()
}

/// `text.slice(0, max)`: JavaScript counts UTF-16 units; a character that would be cut in half is left out.
fn utf16_prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

fn body_excerpt(data: &[u8]) -> String {
    utf16_prefix(&decode_text(data), BODY_EXCERPT_CHARS).to_string()
}

/// Why an attempt got no answer.
enum AttemptError {
    /// The request's own timeout (`TimeoutError`).
    Timeout,
    /// The caller's signal (`AbortError`).
    Aborted,
    Network(anyhow::Error),
}

fn describe_network_error(err: &AttemptError, timeout_ms: u64) -> String {
    let err = match err {
        AttemptError::Timeout => return format!("request timed out after {timeout_ms} ms"),
        AttemptError::Aborted => return "request aborted".to_string(),
        AttemptError::Network(err) => err,
    };
    let non_empty = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    let detail = match err.downcast_ref::<FetchError>() {
        Some(fetch) => non_empty(&fetch.cause_code)
            .or_else(|| non_empty(&fetch.cause_message))
            .unwrap_or_else(|| fetch.message.clone()),
        None => err
            .source()
            .map(|cause| cause.to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| err.to_string()),
    };
    format!("network error: {detail}")
}

/// A Retry-After header as a wait in ms: a number of seconds, or a date.
fn parse_retry_after(header: Option<&str>) -> Option<f64> {
    let header = header.filter(|text| !text.is_empty())?;
    let seconds = js_number(header);
    if seconds.is_finite() {
        return Some((seconds * 1000.0).max(0.0));
    }
    let date = date_parse_ms(header)?;
    let now = chrono::Utc::now().timestamp_millis();
    Some(((date - now) as f64).max(0.0))
}

fn retry_delay(
    attempt: u32,
    retry_after: Option<&str>,
    base_ms: f64,
    delays_ms: Option<&[u64]>,
) -> f64 {
    let planned = match delays_ms.filter(|delays| !delays.is_empty()) {
        Some(delays) => delays[(attempt as usize).min(delays.len() - 1)] as f64,
        None => base_ms * 2f64.powi(attempt as i32) + rand::random::<f64>() * base_ms * 0.5,
    };
    let requested = parse_retry_after(retry_after).unwrap_or(0.0);
    MAX_BACKOFF_MS.min(planned.max(requested))
}

/// `new Headers(init.headers)` plus the defaults: lower-case names, values of one name joined with ", ".
fn request_headers(init: &RequestInit) -> Vec<(String, String)> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    for (name, value) in &init.headers {
        let name = name.to_ascii_lowercase();
        match headers.get_mut(&name) {
            Some(current) => {
                current.push_str(", ");
                current.push_str(value);
            }
            None => {
                headers.insert(name, value.clone());
            }
        }
    }
    if !headers.contains_key("user-agent") {
        headers.insert("user-agent".to_string(), USER_AGENT.to_string());
    }
    if !headers.contains_key("accept") {
        headers.insert(
            "accept".to_string(),
            "application/json, text/plain;q=0.9, */*;q=0.8".to_string(),
        );
    }
    headers.into_iter().collect()
}

/// One attempt: the limiter's wait, then the request and its whole body under the timeout and the caller's signal.
async fn attempt_once(
    request: FetchRequest,
    signal: Option<&CancellationToken>,
    limiter: Option<&Arc<dyn Limiter>>,
    timeout_ms: u64,
) -> Result<FetchResponse, AttemptError> {
    if let Some(limiter) = limiter {
        limiter.take().await;
    }
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        _ = cancelled => Err(AttemptError::Aborted),
        answer = fetch(request) => answer.map_err(AttemptError::Network),
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => Err(AttemptError::Timeout),
    }
}

async fn request(
    url: String,
    init: RequestInit,
    options: HttpOptions,
) -> Result<RawResponse, HttpError> {
    let timeout_ms = options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    let retries = options.retries.unwrap_or(DEFAULT_RETRIES);
    let backoff_base_ms = options.backoff_base_ms.unwrap_or(DEFAULT_BACKOFF_MS) as f64;
    let headers = request_headers(&init);
    let safe_url = redact_url(&url);
    let method = init.method.as_deref().unwrap_or("GET").to_uppercase();
    let report = |info: HttpAttempt| {
        let Some(on_attempt) = &options.on_attempt else {
            return;
        };
        let attempt = HttpAttempt {
            url: safe_url.clone(),
            method: method.clone(),
            attempts: retries.saturating_add(1),
            ..info
        };
        // A trace hook never breaks the request.
        let _ = crate::main_process::catch_panic(|| on_attempt(&attempt));
    };

    let mut attempt: u32 = 0;
    loop {
        let started_at = Instant::now();
        let elapsed = || (started_at.elapsed().as_secs_f64() * 1000.0).round() as u64;
        let fetch_request = FetchRequest {
            url: url.clone(),
            method: method.clone(),
            headers: headers.clone(),
            body: init.body.clone(),
            redirect: init.redirect.clone(),
        };
        let once = || {
            attempt_once(
                fetch_request,
                init.signal.as_ref(),
                options.limiter.as_ref(),
                timeout_ms,
            )
        };
        let answer = match &options.gate {
            Some(gate) => gate.run(once).await,
            None => once().await,
        };
        let res = match answer {
            Ok(res) => res,
            Err(err) => {
                let message = describe_network_error(&err, timeout_ms);
                let caller_aborted = init
                    .signal
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled);
                let will_retry = attempt < retries && !caller_aborted;
                let delay = if will_retry {
                    retry_delay(attempt, None, backoff_base_ms, options.delays_ms.as_deref())
                } else {
                    0.0
                };
                report(HttpAttempt {
                    attempt: attempt + 1,
                    status: 0,
                    duration_ms: elapsed(),
                    error: Some(message.clone()),
                    retry_in_ms: will_retry.then(|| delay.round() as u64),
                    ..HttpAttempt::default()
                });
                if will_retry {
                    if let Some(log) = &options.log {
                        log.debug(format!(
                            "{message} for {safe_url}; retry {}/{retries} in {} ms",
                            attempt + 1,
                            delay.round() as u64
                        ));
                    }
                    sleep(delay as u64).await;
                    attempt += 1;
                    continue;
                }
                return Err(HttpError::new(
                    format!("{message} ({safe_url})"),
                    HttpErrorInfo {
                        status: 0,
                        url,
                        ..HttpErrorInfo::default()
                    },
                ));
            }
        };
        let ok = res.ok();
        let retry_after = res.header("retry-after");
        let status_text = res.status_text.clone().filter(|text| !text.is_empty());
        let retryable = match &options.retry_statuses {
            Some(statuses) => statuses.contains(&res.status),
            None => RETRY_STATUSES.contains(&res.status),
        };
        let will_retry = !ok && attempt < retries && retryable;
        let delay = if will_retry {
            retry_delay(
                attempt,
                retry_after.as_deref(),
                backoff_base_ms,
                options.delays_ms.as_deref(),
            )
        } else {
            0.0
        };
        report(HttpAttempt {
            attempt: attempt + 1,
            status: res.status,
            status_text: status_text.clone(),
            duration_ms: elapsed(),
            bytes: Some(res.body.len() as u64),
            retry_after: retry_after.clone(),
            body: (!ok).then(|| body_excerpt(&res.body)),
            retry_in_ms: will_retry.then(|| delay.round() as u64),
            ..HttpAttempt::default()
        });
        if ok {
            let content_type = res.header("content-type");
            return Ok(RawResponse {
                status: res.status,
                data: res.body,
                content_type,
            });
        }
        if will_retry {
            if let Some(log) = &options.log {
                log.debug(format!(
                    "HTTP {} for {safe_url}; retry {}/{retries} in {} ms",
                    res.status,
                    attempt + 1,
                    delay.round() as u64
                ));
            }
            sleep(delay as u64).await;
            attempt += 1;
            continue;
        }
        let phrase = status_text
            .as_deref()
            .map(|text| format!(" {text}"))
            .unwrap_or_default();
        return Err(HttpError::new(
            format!("HTTP {}{phrase} for {safe_url}", res.status),
            HttpErrorInfo {
                status: res.status,
                status_text,
                url,
                body: Some(body_excerpt(&res.body)),
                retry_after_ms: parse_retry_after(retry_after.as_deref())
                    .map(|ms| ms.round() as i64),
            },
        ));
    }
}

/// An escaped surrogate pair, an escaped surrogate alone, or any other escape of a JSON text.
static JSON_ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\\u[dD][89abAB][0-9a-fA-F]{2}\\u[dD][c-fC-F][0-9a-fA-F]{2}|(\\u[dD][89a-fA-F][0-9a-fA-F]{2})|\\.",
    )
    .expect("static regex")
});

/// `JSON.parse` of a response body, a leading BOM aside; None where it throws.
///
/// PORT-NOTE: JSON.parse takes an escaped lone surrogate ("\ud83d", a text a server cut inside an emoji), which
/// serde_json refuses and no Rust string can hold: it becomes U+FFFD, so one such text does not lose the answer.
fn parse_json_body(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if let Ok(value) = serde_json::from_str(text) {
        return Some(value);
    }
    if !text.contains("\\u") {
        return None;
    }
    let repaired = JSON_ESCAPE.replace_all(text, |caps: &Captures<'_>| {
        if caps.get(1).is_some() {
            "\\ufffd".to_string()
        } else {
            caps[0].to_string()
        }
    });
    serde_json::from_str(&repaired).ok()
}

/// GET/POST a URL and parse the JSON body. Fails with an HttpError for non-2xx responses, network failures and
/// non-JSON bodies.
///
/// PORT-NOTE: the TS cast the parsed JSON to `T` unchecked; a body that is JSON but not a `T` is reported like one
/// that is no JSON (an HttpError with the status and an excerpt). Ask for a `serde_json::Value` to read any JSON.
pub fn http_json<T: DeserializeOwned + 'static>(
    url: &str,
    init: impl Into<Option<RequestInit>>,
    options: impl Into<Option<HttpOptions>>,
) -> impl Future<Output = anyhow::Result<T>> + Send + 'static {
    let url = url.to_string();
    let init = init.into().unwrap_or_default();
    let options = options.into().unwrap_or_default();
    async move {
        let res = request(url.clone(), init, options).await?;
        let text = decode_text(&res.data);
        let invalid = || {
            HttpError::new(
                format!("invalid JSON from {}", redact_url(&url)),
                HttpErrorInfo {
                    status: res.status,
                    url: url.clone(),
                    body: Some(utf16_prefix(&text, BODY_EXCERPT_CHARS).to_string()),
                    ..HttpErrorInfo::default()
                },
            )
        };
        let Some(parsed) = parse_json_body(&text) else {
            return Err(invalid().into());
        };
        match serde_json::from_value::<T>(parsed) {
            Ok(value) => Ok(value),
            Err(_) => Err(invalid().into()),
        }
    }
}

/// Like http_json but returns the raw body text.
pub fn http_text(
    url: &str,
    init: impl Into<Option<RequestInit>>,
    options: impl Into<Option<HttpOptions>>,
) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
    let url = url.to_string();
    let init = init.into().unwrap_or_default();
    let options = options.into().unwrap_or_default();
    async move { Ok(decode_text(&request(url, init, options).await?.data)) }
}

/// The answer of [`http_bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpBytes {
    pub data: Vec<u8>,
    pub content_type: Option<String>,
}

/// Download a binary body (media) with the same retry, Retry-After, limiter and gate handling as http_json, so
/// API-hosted media endpoints that count against thread limits (ScreenScraper mediaJeu.php) are not hammered.
pub fn http_bytes(
    url: &str,
    init: impl Into<Option<RequestInit>>,
    options: impl Into<Option<HttpOptions>>,
) -> impl Future<Output = anyhow::Result<HttpBytes>> + Send + 'static {
    let url = url.to_string();
    let init = init.into().unwrap_or_default();
    let options = options.into().unwrap_or_default();
    async move {
        let res = request(url, init, options).await?;
        Ok(HttpBytes {
            data: res.data,
            content_type: res.content_type,
        })
    }
}

/// PORT-NOTE: the TS wrapped a thrown non-Error value in an Error; in Rust every failure already is an error, so
/// this only gives it the common type.
pub fn to_error(err: impl Into<anyhow::Error>) -> anyhow::Error {
    err.into()
}

/// Re-label an HttpError with a short, service-prefixed message the UI can show ('SteamGridDB: invalid API key').
/// `specific` supplies the service's own wording for a status; the generic text covers the rest.
pub fn service_error(
    service: &str,
    err: &HttpError,
    specific: Option<&dyn Fn(&HttpError) -> Option<String>>,
) -> HttpError {
    let text = specific
        .and_then(|specific| specific(err))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            if err.status == 0 {
                URL_IN_PARENS_AT_END.replace(&err.message, "").into_owned()
            } else if err.status == 429 {
                t_main("mainScrapers.http.rateLimit", None)
            } else if err.status >= 500 {
                t_main(
                    "mainScrapers.http.serverError",
                    Some(&translate_vars! { "status" => err.status }),
                )
            } else if err.body.is_none() {
                FOR_URL_AT_END.replace(&err.message, "").into_owned()
            } else {
                t_main(
                    "mainScrapers.http.unexpected",
                    Some(&translate_vars! { "status" => err.status }),
                )
            }
        });
    HttpError::new(
        format!("{service}: {text}"),
        HttpErrorInfo {
            status: err.status,
            url: err.url.clone(),
            body: err.body.clone(),
            ..HttpErrorInfo::default()
        },
    )
}
