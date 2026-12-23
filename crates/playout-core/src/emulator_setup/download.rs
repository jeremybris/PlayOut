//! HTTPS downloads for the emulator setup: release lookups (JSON / HTML) and archive downloads, streamed to disk
//! with a SHA-256 check, retried on network errors and server errors. Only https:// URLs are ever fetched (also
//! after redirects).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use playout_shared::translate_vars;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::types::ResolvedDownload;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{rename_retry, RenameRetryOptions};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::is_js_whitespace;

/// The method of a [`FetchRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FetchMethod {
    #[default]
    Get,
    Head,
}

impl FetchMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            FetchMethod::Get => "GET",
            FetchMethod::Head => "HEAD",
        }
    }
}

/// What a [`Fetch`] is asked for (`fetch(url, { method, headers })`). Redirects are followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    pub method: FetchMethod,
    /// Header names as written ('User-Agent', 'Accept').
    pub headers: IndexMap<String, String>,
}

/// Response headers (the Fetch API's `Headers`): names compare without case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub fn new() -> Self {
        Headers::default()
    }

    /// Headers from name/value pairs.
    pub fn from_pairs<N: AsRef<str>, V: AsRef<str>>(
        pairs: impl IntoIterator<Item = (N, V)>,
    ) -> Self {
        let mut headers = Headers::new();
        for (name, value) in pairs {
            headers.append(name.as_ref(), value.as_ref());
        }
        headers
    }

    /// Adds a value (a name given twice keeps both, joined by ", " when read).
    pub fn append(&mut self, name: &str, value: &str) {
        self.entries
            .push((name.to_ascii_lowercase(), value.to_string()));
    }

    /// `headers.get(name)`: the header's value (several joined by ", "), or None.
    pub fn get(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let values: Vec<&str> = self
            .entries
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.join(", "))
        }
    }

    /// Every header, names in lower case.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }
}

/// The answer to a [`FetchRequest`] (the parts of a Fetch `Response` the setup reads).
pub struct FetchResponse {
    pub status: u16,
    /// The final URL, after redirects. Fakes in tests leave it empty.
    pub url: String,
    pub headers: Headers,
    /// `response.body`; None when there is none.
    pub body: Option<BoxStream<'static, anyhow::Result<Bytes>>>,
}

impl FetchResponse {
    /// `response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// An answer whose whole body is at hand (tests).
    pub fn from_bytes(status: u16, body: impl Into<Bytes>) -> Self {
        let body: Bytes = body.into();
        FetchResponse {
            status,
            url: String::new(),
            headers: Headers::new(),
            body: Some(futures::stream::once(async move { Ok(body) }).boxed()),
        }
    }

    /// The same answer with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.append(name, value);
        self
    }

    /// `response.text()`: the whole body as UTF-8 text, without a byte order mark (the Fetch API drops it).
    pub async fn text(&mut self) -> anyhow::Result<String> {
        let mut bytes: Vec<u8> = Vec::new();
        if let Some(mut body) = self.body.take() {
            while let Some(chunk) = body.next().await {
                bytes.extend_from_slice(&chunk?);
            }
        }
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// The HTTP seam (`typeof fetch`). A call is cancelled by dropping its future.
pub type Fetch =
    Arc<dyn Fn(FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> + Send + Sync>;

/// What every HTTP call of the emulator setup gets (fetch is injectable for tests).
#[derive(Clone)]
pub struct HttpDeps {
    /// Default: `reqwest`.
    pub fetch: Option<Fetch>,
    /// Cancels lookups and downloads (the user closed PlayOut or cancelled the setup).
    pub signal: Option<CancellationToken>,
    pub log: Logger,
    /// Base delay between attempts (doubled each retry). Default 1000 ms; tests pass 0.
    pub retry_delay_ms: Option<u64>,
}

impl HttpDeps {
    /// The defaults: the real fetch, no cancellation, 1000 ms between attempts.
    pub fn new(log: Logger) -> Self {
        HttpDeps {
            fetch: None,
            signal: None,
            log,
            retry_delay_ms: None,
        }
    }
}

/// Identifies PlayOut to the hosts (never a browser user agent).
pub const USER_AGENT: &str = "PlayOut-Setup (+https://github.com/jeremybris/PlayOut)";

const ATTEMPTS: u32 = 3;
const API_TIMEOUT_MS: u64 = 30_000;
/// A download that sends nothing for this long is abandoned (and retried).
const STALL_TIMEOUT_MS: u64 = 60_000;

/// An HTTP error status (4xx are not retried; 5xx are).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HttpError {
    pub status: u16,
    pub url: String,
    pub message: String,
}

impl HttpError {
    pub fn new(status: u16, url: &str, message: impl Into<String>) -> Self {
        HttpError {
            status,
            url: url.to_string(),
            message: message.into(),
        }
    }
}

/// The call was cancelled through `HttpDeps::signal` (the original's error named `AbortError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This operation was aborted")]
pub struct AbortError;

/// An error that retrying cannot fix (a checksum or size mismatch).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
struct PermanentError(String);

fn permanent(message: impl Into<String>) -> anyhow::Error {
    PermanentError(message.into()).into()
}

/// Fails unless `url` is an https:// URL.
fn require_https(url: &str, what: &str) -> anyhow::Result<()> {
    let https = url::Url::parse(url).is_ok_and(|u| u.scheme() == "https");
    if !https {
        return Err(permanent(format!(
            "refusing a non-https URL for {what}: {url}"
        )));
    }
    Ok(())
}

/// The response's final URL (after redirects) must still be https. Fakes in tests leave it empty.
fn check_final_url(res: &FetchResponse, what: &str) -> anyhow::Result<()> {
    if !res.url.is_empty() {
        require_https(&res.url, what)?;
    }
    Ok(())
}

/// `new URL(url).host` (the port included when it is not the scheme's own), or `url` itself when it is not a URL.
fn host_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or("");
            match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            }
        }
        Err(_) => url.to_string(),
    }
}

/// A readable error for a failed response (GitHub's rate limit is named as such).
fn status_error(res: &FetchResponse, url: &str) -> HttpError {
    let host = host_of(url);
    let limited = res.status == 403 || res.status == 429;
    if host == "api.github.com"
        && limited
        && res.headers.get("x-ratelimit-remaining").as_deref() == Some("0")
    {
        return HttpError::new(
            res.status,
            url,
            t_main("mainEmulatorSetup.download.rateLimit", None),
        );
    }
    if host == "api.github.com" && limited {
        return HttpError::new(
            res.status,
            url,
            t_main(
                "mainEmulatorSetup.download.refused",
                Some(&translate_vars! { "status" => res.status }),
            ),
        );
    }
    HttpError::new(res.status, url, format!("HTTP {} from {host}", res.status))
}

fn aborted(signal: Option<&CancellationToken>) -> bool {
    signal.is_some_and(CancellationToken::is_cancelled)
}

fn is_abort(err: &anyhow::Error, signal: Option<&CancellationToken>) -> bool {
    aborted(signal) || err.downcast_ref::<AbortError>().is_some()
}

/// Whether a failed attempt is worth repeating: network errors, timeouts and 5xx (not 4xx, not cancellation).
fn retryable(err: &anyhow::Error, signal: Option<&CancellationToken>) -> bool {
    if aborted(signal) {
        return false;
    }
    if let Some(http) = err.downcast_ref::<HttpError>() {
        return http.status >= 500 || http.status == 429;
    }
    if err.downcast_ref::<PermanentError>().is_some() {
        return false;
    }
    true
}

async fn sleep(ms: u64, signal: Option<&CancellationToken>) -> anyhow::Result<()> {
    if ms == 0 {
        return Ok(());
    }
    match signal {
        Some(signal) => tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
            _ = signal.cancelled() => Err(AbortError.into()),
        },
        None => {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        }
    }
}

/// Runs `attempt` up to three times, backing off between attempts while the failure is retryable.
async fn with_retries<T, F, Fut>(what: &str, deps: &HttpDeps, mut attempt: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let base = deps.retry_delay_ms.unwrap_or(1000);
    let mut i: u32 = 1;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if i >= ATTEMPTS || !retryable(&err, deps.signal.as_ref()) {
                    return Err(err);
                }
                deps.log
                    .warn(format!("{what}: attempt {i} failed ({err}); retrying"));
                sleep(base.saturating_mul(1 << (i - 1)), deps.signal.as_ref()).await?;
            }
        }
        i += 1;
    }
}

/// `work`, given up when `signal` is cancelled (an [`AbortError`]) or `deadline` passes (`on_deadline()`). The work
/// is polled first, so a call made with a signal that is already cancelled still starts, as `fetch` is still
/// called in the original.
async fn bounded<T>(
    signal: Option<&CancellationToken>,
    deadline: Instant,
    on_deadline: impl FnOnce() -> anyhow::Error,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => futures::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        result = work => result,
        _ = cancelled => Err(AbortError.into()),
        _ = tokio::time::sleep_until(deadline) => Err(on_deadline()),
    }
}

/// `signal` combined with a timeout (`AbortSignal.any([signal, AbortSignal.timeout(ms)])`) around `work`.
async fn with_timeout<T>(
    signal: Option<&CancellationToken>,
    ms: u64,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    bounded(
        signal,
        Instant::now() + Duration::from_millis(ms),
        || anyhow!("The operation was aborted due to timeout"),
        work,
    )
    .await
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch: up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        // As Node's fetch: a host that does not answer the connection in 10 s fails the attempt (and is retried).
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
});

/// The real thing: one request through `reqwest`.
fn default_fetch(request: FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> {
    async move {
        let mut builder = match request.method {
            FetchMethod::Get => CLIENT.get(&request.url),
            FetchMethod::Head => CLIENT.head(&request.url),
        };
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let url = response.url().to_string();
        let mut headers = Headers::new();
        for (name, value) in response.headers() {
            headers.append(name.as_str(), &String::from_utf8_lossy(value.as_bytes()));
        }
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(anyhow::Error::from))
            .boxed();
        Ok(FetchResponse {
            status,
            url,
            headers,
            body: Some(body),
        })
    }
    .boxed()
}

/// One request: https only (also after redirects), PlayOut's user agent, an error for a failed status. Bounding it
/// in time and cancelling it are the caller's (the original passed its `signal` on to fetch).
async fn get(
    url: &str,
    deps: &HttpDeps,
    headers: IndexMap<String, String>,
    method: FetchMethod,
) -> anyhow::Result<FetchResponse> {
    require_https(url, &host_of(url))?;
    let mut all: IndexMap<String, String> = IndexMap::new();
    all.insert("User-Agent".to_string(), USER_AGENT.to_string());
    all.extend(headers);
    let request = FetchRequest {
        url: url.to_string(),
        method,
        headers: all,
    };
    let mut res = match &deps.fetch {
        Some(fetch) => fetch(request).await?,
        None => default_fetch(request).await?,
    };
    check_final_url(&res, &host_of(url))?;
    if !res.ok() {
        // `res.body?.cancel()`: the rest of the answer is not read.
        res.body = None;
        return Err(status_error(&res, url).into());
    }
    Ok(res)
}

fn api_headers(url: &str, headers: Option<&IndexMap<String, String>>) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    if host_of(url) == "api.github.com" {
        out.insert(
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        );
    }
    if let Some(headers) = headers {
        out.extend(headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    out
}

/// GET a JSON document (GitHub API calls send its Accept header). Retries network errors and 5xx.
pub async fn fetch_json<T: DeserializeOwned>(
    url: &str,
    deps: &HttpDeps,
    headers: Option<&IndexMap<String, String>>,
) -> anyhow::Result<T> {
    with_retries(url, deps, move || async move {
        let text = with_timeout(deps.signal.as_ref(), API_TIMEOUT_MS, async {
            let mut res = get(url, deps, api_headers(url, headers), FetchMethod::Get).await?;
            res.text().await
        })
        .await?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| permanent(format!("{} did not answer with JSON", host_of(url))))?;
        // PORT-NOTE: the TypeScript cast the parsed document to T unchecked; here a document of another shape
        // fails, as an error that is not retried.
        serde_json::from_value::<T>(value).map_err(|err| {
            permanent(format!(
                "{} answered with unexpected JSON: {err}",
                host_of(url)
            ))
        })
    })
    .await
}

/// GET a text document (an HTML index, a .sha256 file). Retries network errors and 5xx.
pub async fn fetch_text(url: &str, deps: &HttpDeps) -> anyhow::Result<String> {
    with_retries(url, deps, move || async move {
        with_timeout(deps.signal.as_ref(), API_TIMEOUT_MS, async {
            let mut res = get(url, deps, IndexMap::new(), FetchMethod::Get).await?;
            res.text().await
        })
        .await
    })
    .await
}

/// HEAD a file (following redirects): its headers, to tell which build a fixed "latest" URL holds right now (ETag,
/// Last-Modified, Content-Length). Retries network errors and 5xx.
pub async fn fetch_headers(url: &str, deps: &HttpDeps) -> anyhow::Result<Headers> {
    with_retries(url, deps, move || async move {
        with_timeout(deps.signal.as_ref(), API_TIMEOUT_MS, async {
            let mut res = get(url, deps, IndexMap::new(), FetchMethod::Head).await?;
            res.body = None;
            Ok(res.headers)
        })
        .await
    })
    .await
}

/// A file name safe to join to a folder: its last path segment, without characters Windows rejects.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['\\', '/']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .filter(|c| (*c as u32) >= 32)
        .collect();
    let clean = clean.trim_matches(|c: char| c == '.' || is_js_whitespace(c));
    if clean.is_empty() {
        "download".to_string()
    } else {
        clean.to_string()
    }
}

/// `Number(header) || size || 0`.
fn total_bytes(content_length: Option<String>, size: Option<u64>) -> u64 {
    let from_header = content_length
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as u64);
    from_header.or(size.filter(|s| *s != 0)).unwrap_or(0)
}

const RM_FILE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// Called with the bytes received so far and the total (0 when unknown).
pub type OnBytes<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

/// One attempt of [`download_file`]: streamed to `part` while hashing, then checked.
async fn download_attempt(
    d: &ResolvedDownload,
    name: &str,
    part: &Path,
    expected: Option<&str>,
    deps: &HttpDeps,
    on_bytes: Option<OnBytes<'_>>,
) -> anyhow::Result<()> {
    // A stall timer, reset on every chunk: a big download may take long, but must not hang.
    let stall = Duration::from_millis(STALL_TIMEOUT_MS);
    let stalled = || anyhow!(t_main("mainEmulatorSetup.download.stalled", None));
    let signal = deps.signal.as_ref();
    let mut deadline = Instant::now() + stall;

    let mut res = bounded(
        signal,
        deadline,
        stalled,
        get(&d.url, deps, IndexMap::new(), FetchMethod::Get),
    )
    .await?;
    let Some(mut body) = res.body.take() else {
        return Err(anyhow!(t_main(
            "mainEmulatorSetup.download.noData",
            Some(&translate_vars! { "file" => name }),
        )));
    };
    let total = total_bytes(res.headers.get("content-length"), d.size);
    let mut hash = Sha256::new();
    let mut got: u64 = 0;
    let mut file = bounded(signal, deadline, stalled, async {
        Ok(tokio::fs::File::create(part).await?)
    })
    .await?;
    loop {
        // `bounded` polls the work first: while data keeps coming, only this check sees the cancellation.
        if aborted(signal) {
            return Err(AbortError.into());
        }
        let chunk = bounded(signal, deadline, stalled, async { Ok(body.next().await) }).await?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk?;
        deadline = Instant::now() + stall;
        hash.update(&chunk);
        got += chunk.len() as u64;
        if let Some(on_bytes) = on_bytes {
            on_bytes(got, total);
        }
        bounded(signal, deadline, stalled, async {
            Ok(file.write_all(&chunk).await?)
        })
        .await?;
    }
    bounded(signal, deadline, stalled, async { Ok(file.flush().await?) }).await?;
    drop(file);
    if let Some(size) = d.size {
        if got != size {
            return Err(permanent(t_main(
                "mainEmulatorSetup.download.wrongSize",
                Some(&translate_vars! { "file" => name, "size" => got, "expected" => size }),
            )));
        }
    }
    let actual = hex::encode(hash.finalize());
    if let Some(expected) = expected {
        if !expected.is_empty() && actual != expected {
            return Err(permanent(t_main(
                "mainEmulatorSetup.download.checksum",
                Some(&translate_vars! { "file" => name }),
            )));
        }
    }
    Ok(())
}

/// Download `d` into `dir` as `<dir>/<fileName>`: streamed to `<fileName>.part` while hashing, checked against
/// `d.sha256` and `d.size` when given, then renamed into place. Network errors and 5xx are retried (three
/// attempts); a mismatch is not. The .part file never survives a failure. Returns the saved file's path. `on_bytes`
/// is called for every chunk (throttling is the caller's job).
pub async fn download_file(
    d: &ResolvedDownload,
    dir: impl AsRef<Path>,
    deps: &HttpDeps,
    on_bytes: Option<OnBytes<'_>>,
) -> anyhow::Result<PathBuf> {
    let dir = dir.as_ref();
    let name = safe_file_name(&d.file_name);
    require_https(&d.url, &name)?;
    let target = dir.join(&name);
    let part = dir.join(format!("{name}.part"));
    let expected = d.sha256.as_ref().map(|s| s.to_lowercase());
    tokio::fs::create_dir_all(dir).await?;

    let result: anyhow::Result<PathBuf> = async {
        let (name_ref, part_ref, expected_ref) =
            (name.as_str(), part.as_path(), expected.as_deref());
        with_retries(name_ref, deps, move || {
            download_attempt(d, name_ref, part_ref, expected_ref, deps, on_bytes)
        })
        .await?;
        rm(&target, RM_FILE).await?;
        rename_retry(&part, &target, RenameRetryOptions::default()).await?;
        deps.log.info(format!("downloaded {name} ({})", d.version));
        Ok(target.clone())
    }
    .await;
    if let Err(err) = &result {
        if is_abort(err, deps.signal.as_ref()) && aborted(deps.signal.as_ref()) {
            deps.log.info(format!("{name}: download cancelled"));
        }
    }
    // `finally`: the .part file never survives.
    let _ = rm(&part, RM_FILE).await;
    result
}
