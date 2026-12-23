// A conditional-GET cache for the recompilation catalogs, GitHub release lists and READMEs: each URL's body is kept
// in a file with its ETag / Last-Modified, a fresh copy is used as is, a stale one is revalidated (If-None-Match /
// If-Modified-Since; a 304 costs nothing against GitHub's 60-an-hour anonymous limit), and when the host cannot be
// reached (or rate-limits) the cached copy of any age is used and reported as offline.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use rand::RngCore;
use serde::Serialize;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::logger::Logger;
use crate::util::real_fs::{rm, RmOptions};

/// The HTTP seam (`typeof fetch`): the same one the emulator setup uses. A call is cancelled by dropping its future.
pub use crate::emulator_setup::download::{
    AbortError, Fetch, FetchMethod, FetchRequest, FetchResponse, Headers,
};

/// Identifies PlayOut to the hosts (never a browser user agent).
pub const RECOMP_USER_AGENT: &str = "PlayOut (+https://github.com/jeremybris/PlayOut)";

/// The clock of [`CachedFetchDeps`]: milliseconds since the epoch.
pub type Now = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone)]
pub struct CachedFetchDeps {
    /// Folder the cache files live in (made on first write).
    pub dir: PathBuf,
    /// Default: `reqwest`.
    pub fetch: Option<Fetch>,
    pub log: Logger,
    pub signal: Option<CancellationToken>,
    /// Clock (tests).
    pub now: Option<Now>,
    pub timeout_ms: Option<u64>,
}

impl CachedFetchDeps {
    /// The defaults: the real fetch and clock, no cancellation, the default timeout.
    pub fn new(dir: impl Into<PathBuf>, log: Logger) -> Self {
        CachedFetchDeps {
            dir: dir.into(),
            fetch: None,
            log,
            signal: None,
            now: None,
            timeout_ms: None,
        }
    }
}

/// Where a [`CachedResult`]'s body came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CachedFrom {
    /// The network (200).
    Network,
    /// Revalidated (304).
    Revalidated,
    /// The cache (fresh).
    Cache,
    /// A stale copy (the host could not be reached).
    Offline,
}

impl CachedFrom {
    /// The original string.
    pub fn as_str(&self) -> &'static str {
        match self {
            CachedFrom::Network => "network",
            CachedFrom::Revalidated => "revalidated",
            CachedFrom::Cache => "cache",
            CachedFrom::Offline => "offline",
        }
    }
}

impl std::fmt::Display for CachedFrom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CachedFrom {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "network" => Ok(CachedFrom::Network),
            "revalidated" => Ok(CachedFrom::Revalidated),
            "cache" => Ok(CachedFrom::Cache),
            "offline" => Ok(CachedFrom::Offline),
            other => Err(anyhow!("unknown CachedFrom: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedResult {
    pub body: String,
    /// Where the body came from: the network (200), revalidated (304), the cache (fresh) or a stale copy (offline).
    pub from: CachedFrom,
    /// When the body was last confirmed by the host (ms).
    pub fetched_at: i64,
}

/// What `<key>.meta.json` holds (the key order is the file's).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
    fetched_at: i64,
}

/// A cached copy: the meta file as it was read (the original cast the parsed JSON without checking it) and the body.
struct Cached {
    meta: Map<String, Value>,
    body: String,
}

impl Cached {
    /// `meta.fetchedAt`; None when the file has none (such a copy is never fresh).
    fn fetched_at(&self) -> Option<i64> {
        let value = self.meta.get("fetchedAt")?;
        value.as_i64().or_else(|| value.as_f64().map(|n| n as i64))
    }

    /// A header value kept from the last answer (`meta.etag`, `meta.lastModified`): only a non-empty text counts.
    fn kept(&self, key: &str) -> Option<&str> {
        self.meta
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    }
}

const DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// The cache file base name of a URL (stable, filesystem-safe).
pub fn cache_key(url: &str) -> String {
    let digest = hex::encode(Sha1::digest(url.as_bytes()));
    digest[..20].to_string()
}

/// An error whose cached copy could not stand in (nothing cached).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FetchFailed {
    pub message: String,
    pub status: Option<u16>,
    /// GitHub's rate limit was hit (403/429 with x-ratelimit-remaining 0, or a 429).
    pub rate_limited: bool,
}

impl FetchFailed {
    pub fn new(message: impl Into<String>, status: Option<u16>, rate_limited: bool) -> Self {
        FetchFailed {
            message: message.into(),
            status,
            rate_limited,
        }
    }
}

async fn read_cached(dir: &Path, key: &str) -> Option<Cached> {
    let (meta_text, body) = tokio::join!(
        tokio::fs::read(dir.join(format!("{key}.meta.json"))),
        tokio::fs::read(dir.join(format!("{key}.body")))
    );
    let meta_text = String::from_utf8_lossy(&meta_text.ok()?).into_owned();
    let body = String::from_utf8_lossy(&body.ok()?).into_owned();
    // PORT-NOTE: the original used whatever JSON the meta file held; a meta file that is JSON but no object (which
    // PlayOut never writes) made it throw or read nothing. Here it counts as a corrupt entry: nothing cached.
    match serde_json::from_str::<Value>(&meta_text).ok()? {
        Value::Object(meta) => Some(Cached { meta, body }),
        _ => None,
    }
}

async fn write_atomic(file: &Path, text: &str) -> std::io::Result<()> {
    // Unique per write: two lookups of one URL at once must not share a temp file.
    let mut random = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut random);
    let mut tmp = file.as_os_str().to_os_string();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        hex::encode(random)
    ));
    let tmp = PathBuf::from(tmp);
    let written = async {
        tokio::fs::write(&tmp, text).await?;
        tokio::fs::rename(&tmp, file).await
    }
    .await;
    if let Err(err) = written {
        // Windows refuses the rename while another write (or a virus scanner) holds the target: drop the temp file.
        let _ = rm(
            &tmp,
            RmOptions {
                force: true,
                ..RmOptions::default()
            },
        )
        .await;
        return Err(err);
    }
    Ok(())
}

async fn write_cached(
    dir: &Path,
    key: &str,
    meta: &impl Serialize,
    body: Option<&str>,
) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    if let Some(body) = body {
        write_atomic(&dir.join(format!("{key}.body")), body).await?;
    }
    let text = serde_json::to_string(meta).map_err(std::io::Error::other)?;
    write_atomic(&dir.join(format!("{key}.meta.json")), &text).await
}

/// The options of [`cached_fetch`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CachedFetchOptions {
    /// A cached copy younger than this is used without asking the host (0 = always revalidate).
    pub max_age_ms: i64,
    /// Revalidate even a fresh copy.
    pub force: Option<bool>,
    pub headers: Option<IndexMap<String, String>>,
    /// A 404 is treated like any other failed answer (not cached as an empty body).
    pub not_found_is_error: Option<bool>,
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch (`redirect: 'follow'`): up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        // As Node's fetch: a host that does not answer the connection in 10 s has failed (the cached copy is used then).
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
});

/// The real thing: one GET through `reqwest`.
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

/// `new URL(url).host`: the host, with its port when the URL names one that is not the scheme's own.
fn host_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => match (parsed.host_str(), parsed.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            (None, _) => String::new(),
        },
        // PORT-NOTE: `new URL` threw a TypeError here; the text asked for stands in for the host.
        Err(_) => url.to_string(),
    }
}

/// `work` under the caller's signal and the timeout (`AbortSignal.any([deps.signal, AbortSignal.timeout(ms)])`):
/// what it gives, or the error fetch rejected with when its signal fired.
async fn bounded<T>(
    signal: Option<&CancellationToken>,
    deadline: Instant,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        // What the work has already given wins over a signal fired meanwhile.
        biased;
        result = work => result,
        _ = cancelled => Err(AbortError.into()),
        _ = tokio::time::sleep_until(deadline) => {
            Err(anyhow!("The operation was aborted due to timeout"))
        }
    }
}

/// GET `url` as text through the cache. `max_age_ms`: a cached copy younger than this is used without asking the host
/// (0 = always revalidate). `force`: revalidate even a fresh copy. 404 is cached as an empty body (a repo without a
/// README) unless `not_found_is_error`, where it is treated like any other failed answer (a catalog that briefly 404s
/// must not replace the cached copy with nothing). Fails with FetchFailed only when the host fails and nothing is
/// cached (and with the fetch's own error when the caller's signal stopped it).
pub async fn cached_fetch(
    url: &str,
    deps: &CachedFetchDeps,
    opts: CachedFetchOptions,
) -> anyhow::Result<CachedResult> {
    let now = || match &deps.now {
        Some(now) => now(),
        None => chrono::Utc::now().timestamp_millis(),
    };
    let aborted = || deps.signal.as_ref().is_some_and(|s| s.is_cancelled());
    let key = cache_key(url);
    let cached = read_cached(&deps.dir, &key).await;
    if let Some(cached) = &cached {
        if !opts.force.unwrap_or(false) {
            if let Some(fetched_at) = cached.fetched_at() {
                if now().saturating_sub(fetched_at) < opts.max_age_ms {
                    return Ok(CachedResult {
                        body: cached.body.clone(),
                        from: CachedFrom::Cache,
                        fetched_at,
                    });
                }
            }
        }
    }
    // The stale copy standing in for an answer the host did not give.
    let offline = |cached: Cached| CachedResult {
        fetched_at: cached.fetched_at().unwrap_or(0),
        body: cached.body,
        from: CachedFrom::Offline,
    };

    let mut headers: IndexMap<String, String> = IndexMap::new();
    headers.insert("User-Agent".to_string(), RECOMP_USER_AGENT.to_string());
    if let Some(extra) = &opts.headers {
        for (name, value) in extra {
            headers.insert(name.clone(), value.clone());
        }
    }
    if let Some(cached) = &cached {
        if let Some(etag) = cached.kept("etag") {
            headers.insert("If-None-Match".to_string(), etag.to_string());
        }
        if let Some(last_modified) = cached.kept("lastModified") {
            headers.insert("If-Modified-Since".to_string(), last_modified.to_string());
        }
    }
    let deadline =
        Instant::now() + Duration::from_millis(deps.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
    let request = FetchRequest {
        url: url.to_string(),
        method: FetchMethod::Get,
        headers,
    };
    let asked = match &deps.fetch {
        Some(fetch) => bounded(deps.signal.as_ref(), deadline, fetch(request)).await,
        None => bounded(deps.signal.as_ref(), deadline, default_fetch(request)).await,
    };
    let mut res = match asked {
        Ok(res) => res,
        Err(err) => {
            if aborted() {
                return Err(err);
            }
            if let Some(cached) = cached {
                deps.log
                    .warn(format!("{url}: {err}; using the cached copy"));
                return Ok(offline(cached));
            }
            return Err(FetchFailed::new(
                format!("{} could not be reached: {err}", host_of(url)),
                None,
                false,
            )
            .into());
        }
    };
    let cached = match cached {
        Some(cached) if res.status == 304 => {
            let fetched_at = now();
            let mut meta = cached.meta;
            meta.insert("fetchedAt".to_string(), Value::from(fetched_at));
            let _ = write_cached(&deps.dir, &key, &meta, None).await;
            return Ok(CachedResult {
                body: cached.body,
                from: CachedFrom::Revalidated,
                fetched_at,
            });
        }
        other => other,
    };
    if res.status == 404 && !opts.not_found_is_error.unwrap_or(false) {
        let meta = Meta {
            url: url.to_string(),
            etag: None,
            last_modified: None,
            fetched_at: now(),
        };
        let _ = write_cached(&deps.dir, &key, &meta, Some("")).await;
        return Ok(CachedResult {
            body: String::new(),
            from: CachedFrom::Network,
            fetched_at: meta.fetched_at,
        });
    }
    if !res.ok() {
        let rate_limited = res.status == 429
            || (res.status == 403
                && res.headers.get("x-ratelimit-remaining").as_deref() == Some("0"));
        if let Some(cached) = cached {
            deps.log
                .warn(format!("{url}: HTTP {}; using the cached copy", res.status));
            return Ok(offline(cached));
        }
        let host = host_of(url);
        let message = if rate_limited {
            if host == "api.github.com" {
                "GitHub's limit of requests without an account was reached; try again within the hour"
                    .to_string()
            } else {
                format!("{host} is turning away requests for now; try again later")
            }
        } else {
            format!("{host} answered HTTP {}", res.status)
        };
        return Err(FetchFailed::new(message, Some(res.status), rate_limited).into());
    }
    let body = match bounded(deps.signal.as_ref(), deadline, res.text()).await {
        Ok(body) => body,
        Err(err) => {
            // The connection dropped (or timed out) while the body was arriving: the same as not reaching the host.
            if aborted() {
                return Err(err);
            }
            if let Some(cached) = cached {
                deps.log
                    .warn(format!("{url}: {err}; using the cached copy"));
                return Ok(offline(cached));
            }
            return Err(FetchFailed::new(
                format!("{} could not be reached: {err}", host_of(url)),
                None,
                false,
            )
            .into());
        }
    };
    let meta = Meta {
        url: url.to_string(),
        etag: res.headers.get("etag"),
        last_modified: res.headers.get("last-modified"),
        fetched_at: now(),
    };
    if let Err(err) = write_cached(&deps.dir, &key, &meta, Some(&body)).await {
        deps.log.warn(format!("could not cache {url}: {err}"));
    }
    Ok(CachedResult {
        body,
        from: CachedFrom::Network,
        fetched_at: meta.fetched_at,
    })
}
