//! What the Worker runtime gave the TypeScript without being asked: the global `fetch`, `Date.now()`,
//! `setTimeout`, `Math.random()`, `crypto.randomUUID()` and `console.error`.
//!
//! Every one of them is a seam the callers can replace (`Deps`, `DbRepoRef`, `AppAuthDeps`); these are the
//! defaults. Inside the Worker (wasm32, the `worker` feature) they are the runtime's own, from
//! src/worker_entry.rs; on a native build they are tokio, reqwest, the system clock, `rand` and `uuid`.

use std::rc::Rc;

use futures::future::LocalBoxFuture;

/// Milliseconds since the epoch (`Date.now`).
pub type NowFn = Rc<dyn Fn() -> i64>;
/// A fresh id for a suggest/ branch.
pub type IdFn = Rc<dyn Fn() -> String>;
/// Waits that many milliseconds.
pub type SleepFn = Rc<dyn Fn(u64) -> LocalBoxFuture<'static, ()>>;
/// A number in [0, 1) (`Math.random`).
pub type RandomFn = Rc<dyn Fn() -> f64>;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::rc::Rc;
    use std::sync::LazyLock;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use async_trait::async_trait;
    use futures::future::LocalBoxFuture;

    use crate::http::{Fetch, FetchRef, Headers, HttpRequest, HttpResponse};

    pub fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }

    pub fn random() -> f64 {
        rand::random::<f64>()
    }

    pub fn random_uuid() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    pub fn sleep(ms: u64) -> LocalBoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }

    pub fn log_error(message: &str) {
        tracing::error!("{message}");
    }

    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            // As fetch: no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
            .no_proxy()
            .build()
            .unwrap_or_default()
    });

    /// The global `fetch` of a native build: one shared reqwest client.
    struct ReqwestFetch;

    #[async_trait(?Send)]
    impl Fetch for ReqwestFetch {
        async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
            let mut call = CLIENT.request(method, &request.url);
            for (name, value) in request.headers.iter() {
                call = call.header(name, value);
            }
            if let Some(body) = request.body {
                call = call.body(body);
            }
            let response = call.send().await?;
            let status = response.status().as_u16();
            let mut headers = Headers::new();
            for (name, value) in response.headers() {
                headers.append(name.as_str(), &String::from_utf8_lossy(value.as_bytes()));
            }
            let body = response.bytes().await?.to_vec();
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        }
    }

    pub fn default_fetch() -> FetchRef {
        Rc::new(ReqwestFetch)
    }

    /// What signs the GitHub App's JWT on a native build: the `rsa` crate (WebCrypto inside the Worker).
    pub fn default_signer() -> Rc<dyn crate::appauth::Rs256Signer> {
        Rc::new(crate::appauth::RustRs256Signer)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{default_fetch, default_signer, log_error, now_ms, random, random_uuid, sleep};

#[cfg(all(target_arch = "wasm32", feature = "worker"))]
pub use crate::worker_entry::runtime::{
    default_fetch, default_signer, log_error, now_ms, random, random_uuid, sleep,
};

#[cfg(all(target_arch = "wasm32", not(feature = "worker")))]
compile_error!(
    "playout-relay on wasm32 is the Cloudflare Worker: build it with `--features worker` (the runtime's fetch, \
     clock, timers and random numbers come from src/worker_entry.rs)"
);

/// The injected clock, or the runtime's.
pub fn now_or_default(now: Option<&NowFn>) -> i64 {
    now.map_or_else(now_ms, |f| f())
}
