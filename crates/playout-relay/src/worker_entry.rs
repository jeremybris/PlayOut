//! The Cloudflare Worker: what `export default { fetch }` and `export { DbRateLimiter }` were in src/index.ts.
//!
//! Everything the relay decides is in the other modules, behind traits; this file ties those traits to the
//! Workers runtime with the `worker` crate: the incoming request and its answer, the global `fetch`, the
//! RATE_LIMIT KV namespace, the DB_LIMITS Durable Object namespace and the object's own storage, WebCrypto for the
//! GitHub App's JWT, the clock, timers and random numbers.
//!
//! Built only with the cargo feature `worker`, for wasm32-unknown-unknown (wrangler.toml's build command). The
//! feature also type-checks on a native target (`cargo check -p playout-relay --features worker`), where nothing
//! here can run.

use std::rc::Rc;

use async_trait::async_trait;
use serde_json::Value;
use wasm_bindgen::JsValue;
use worker::{
    durable_object, event, Context, DurableObject, KvStore, Method, ObjectNamespace, Request,
    RequestInit, Response, ResponseBuilder, State, Storage, Stub,
};

use crate::db_limiter::{DurableObjectNamespace, DurableObjectStorage};
use crate::http::{Fetch, FetchRef, Headers, HttpRequest, HttpResponse};
use crate::index::{handle, Env};
use crate::js;
use crate::ratelimit::{CounterStore, PutOptions};

/// An error of the `worker` crate (it holds JavaScript values, so anyhow cannot carry it as it is).
fn runtime_error(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

/// A thrown JavaScript value.
fn thrown(e: JsValue) -> anyhow::Error {
    let message = e
        .as_string()
        .or_else(|| {
            js_sys::Reflect::get(&e, &JsValue::from_str("message"))
                .ok()
                .and_then(|m| m.as_string())
        })
        .unwrap_or_else(|| format!("{e:?}"));
    anyhow::anyhow!("{message}")
}

/// What the handlers answer the runtime when the relay itself failed (the runtime turns it into a plain 500).
fn handler_error(e: anyhow::Error) -> worker::Error {
    worker::Error::RustError(format!("{e:#}"))
}

// ---------------------------------------------------------------------------------------------------------------
// Requests and responses

/// The runtime's request as the relay reads it. The body is read whole, as `request.text()` did.
async fn http_request_of(mut request: Request) -> worker::Result<HttpRequest> {
    let method = request.inner().method();
    let url = request.inner().url();
    let mut headers = Headers::new();
    for (name, value) in request.headers().entries() {
        headers.append(&name, &value);
    }
    let body = request.bytes().await?;
    Ok(HttpRequest {
        method,
        url,
        headers,
        body: if body.is_empty() { None } else { Some(body) },
    })
}

/// The relay's answer as the runtime sends it.
fn worker_response_of(response: HttpResponse) -> worker::Result<Response> {
    let headers = worker::Headers::new();
    for (name, value) in response.headers.iter() {
        headers.append(name, value)?;
    }
    let builder = ResponseBuilder::new()
        .with_status(response.status)
        .with_headers(headers);
    Ok(if response.body.is_empty() {
        builder.empty()
    } else {
        builder.fixed(response.body)
    })
}

/// A request of the relay's (to GitHub, or to the Durable Object) as the runtime sends it.
fn worker_request_of(request: &HttpRequest) -> anyhow::Result<Request> {
    let headers = worker::Headers::new();
    for (name, value) in request.headers.iter() {
        headers.append(name, value).map_err(runtime_error)?;
    }
    let mut init = RequestInit::new();
    init.with_method(Method::from(request.method.clone()))
        .with_headers(headers);
    if let Some(body) = &request.body {
        init.with_body(Some(js_sys::Uint8Array::from(body.as_slice()).into()));
    }
    Request::new_with_init(&request.url, &init).map_err(runtime_error)
}

/// An answer the runtime received, as the relay reads it.
async fn http_response_of(mut response: Response) -> anyhow::Result<HttpResponse> {
    let status = response.status_code();
    let mut headers = Headers::new();
    for (name, value) in response.headers().entries() {
        headers.append(&name, &value);
    }
    let body = response.bytes().await.map_err(runtime_error)?;
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// The runtime's own: fetch, WebCrypto, the clock, timers, random numbers (platform.rs uses these on wasm32)

pub mod runtime {
    use std::rc::Rc;
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::future::LocalBoxFuture;
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    use super::{http_response_of, runtime_error, thrown, worker_request_of};
    use crate::appauth::{key_not_imported, Rs256Signer};
    use crate::http::{Fetch, FetchRef, HttpRequest, HttpResponse};

    /// `Date.now()`.
    pub fn now_ms() -> i64 {
        js_sys::Date::now() as i64
    }

    /// `Math.random()`.
    pub fn random() -> f64 {
        js_sys::Math::random()
    }

    fn crypto() -> Result<web_sys::Crypto, JsValue> {
        js_sys::global()
            .unchecked_into::<web_sys::WorkerGlobalScope>()
            .crypto()
    }

    /// `crypto.randomUUID()`.
    pub fn random_uuid() -> String {
        match crypto() {
            Ok(crypto) => crypto.random_uuid(),
            // PORT-NOTE: the TypeScript would have thrown here. A Worker always has `crypto`; without it the id
            // (the tail of a suggest/ branch's name) is made from Math.random in the same shape.
            Err(_) => {
                let hex = |digits: usize| -> String {
                    (0..digits)
                        .map(|_| format!("{:x}", (random() * 16.0) as u32 & 15))
                        .collect()
                };
                format!("{}-{}-4{}-a{}-{}", hex(8), hex(4), hex(3), hex(3), hex(12))
            }
        }
    }

    /// `new Promise((resolve) => setTimeout(resolve, ms))`.
    pub fn sleep(ms: u64) -> LocalBoxFuture<'static, ()> {
        Box::pin(worker::Delay::from(Duration::from_millis(ms)))
    }

    /// `console.error`.
    pub fn log_error(message: &str) {
        worker::console_error!("{}", message);
    }

    /// The global `fetch`.
    struct GlobalFetch;

    #[async_trait(?Send)]
    impl Fetch for GlobalFetch {
        async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
            let request = worker_request_of(&request)?;
            let response = worker::Fetch::Request(request)
                .send()
                .await
                .map_err(runtime_error)?;
            http_response_of(response).await
        }
    }

    pub fn default_fetch() -> FetchRef {
        Rc::new(GlobalFetch)
    }

    /// RS256 with `crypto.subtle`, as src/appauth.ts signed.
    struct WebCryptoSigner;

    #[async_trait(?Send)]
    impl Rs256Signer for WebCryptoSigner {
        async fn sign(&self, pkcs8: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>> {
            let subtle = crypto().map_err(thrown)?.subtle();
            // importKey('pkcs8', pkcs8, { name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }, false, ['sign'])
            let algorithm = js_sys::Object::new();
            js_sys::Reflect::set(
                &algorithm,
                &JsValue::from_str("name"),
                &JsValue::from_str("RSASSA-PKCS1-v1_5"),
            )
            .map_err(thrown)?;
            js_sys::Reflect::set(
                &algorithm,
                &JsValue::from_str("hash"),
                &JsValue::from_str("SHA-256"),
            )
            .map_err(thrown)?;
            let usages = js_sys::Array::of1(&JsValue::from_str("sign"));
            let key_data = js_sys::Uint8Array::from(pkcs8);
            let imported = match subtle
                .import_key_with_object("pkcs8", &key_data, &algorithm, false, &usages)
            {
                Ok(promise) => JsFuture::from(promise).await,
                Err(e) => Err(e),
            };
            // Whatever WebCrypto said is dropped: the message must say nothing of the key.
            let key: web_sys::CryptoKey =
                imported.map_err(|_| key_not_imported())?.unchecked_into();
            let promise = subtle
                .sign_with_str_and_buffer_source(
                    "RSASSA-PKCS1-v1_5",
                    &key,
                    &js_sys::Uint8Array::from(data),
                )
                .map_err(thrown)?;
            let signature = JsFuture::from(promise).await.map_err(thrown)?;
            Ok(js_sys::Uint8Array::new(&signature).to_vec())
        }
    }

    pub fn default_signer() -> Rc<dyn Rs256Signer> {
        Rc::new(WebCryptoSigner)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Bindings

/// The RATE_LIMIT KV namespace.
struct KvCounters(KvStore);

#[async_trait(?Send)]
impl CounterStore for KvCounters {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.0.get(key).text().await.map_err(runtime_error)
    }

    async fn put(&self, key: &str, value: &str, options: Option<PutOptions>) -> anyhow::Result<()> {
        let mut put = self.0.put(key, value).map_err(runtime_error)?;
        if let Some(ttl) = options.and_then(|o| o.expiration_ttl) {
            put = put.expiration_ttl(ttl);
        }
        put.execute().await.map_err(runtime_error)
    }
}

/// A Durable Object's stub: its `fetch` runs the object's.
struct StubFetch(Stub);

#[async_trait(?Send)]
impl Fetch for StubFetch {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        let request = worker_request_of(&request)?;
        let response = self
            .0
            .fetch_with_request(request)
            .await
            .map_err(runtime_error)?;
        http_response_of(response).await
    }
}

/// The DB_LIMITS Durable Object namespace.
struct Namespace(ObjectNamespace);

impl DurableObjectNamespace for Namespace {
    fn stub_for_name(&self, name: &str) -> anyhow::Result<FetchRef> {
        let stub = self
            .0
            .id_from_name(name)
            .and_then(|id| id.get_stub())
            .map_err(runtime_error)?;
        Ok(Rc::new(StubFetch(stub)))
    }
}

/// A stored value as JavaScript holds it: the limiter stores a number (the hour) and text (the counters).
fn js_value_of(value: &Value) -> anyhow::Result<JsValue> {
    Ok(match value {
        Value::Null => JsValue::NULL,
        Value::Bool(b) => JsValue::from_bool(*b),
        Value::Number(n) => JsValue::from_f64(js::number_of(n)),
        Value::String(text) => JsValue::from_str(text),
        other => js_sys::JSON::parse(&js::json_stringify(other)).map_err(thrown)?,
    })
}

/// The Durable Object's own storage (`state.storage`).
struct ObjectStorage(Storage);

#[async_trait(?Send)]
impl DurableObjectStorage for ObjectStorage {
    async fn get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        self.0.get::<Value>(key).await.map_err(runtime_error)
    }

    async fn put(&self, key: &str, value: Value) -> anyhow::Result<()> {
        self.0
            .put_raw(key, js_value_of(&value)?)
            .await
            .map_err(runtime_error)
    }

    async fn delete_all(&self) -> anyhow::Result<()> {
        self.0.delete_all().await.map_err(runtime_error)
    }
}

/// The relay's `Env` out of the Worker's: variables and secrets are text, a missing one is None.
fn env_of(env: &worker::Env) -> Env {
    let text = |name: &str| env.var(name).ok().map(|v| v.to_string());
    Env {
        github_app_id: text("GITHUB_APP_ID"),
        github_app_private_key: text("GITHUB_APP_PRIVATE_KEY"),
        github_app_installation_id: text("GITHUB_APP_INSTALLATION_ID"),
        github_token: text("GITHUB_TOKEN"),
        rate_limit: env
            .kv("RATE_LIMIT")
            .ok()
            .map(|kv| Rc::new(KvCounters(kv)) as Rc<dyn CounterStore>),
        repo_owner: text("REPO_OWNER"),
        repo_name: text("REPO_NAME"),
        base_branch: text("BASE_BRANCH"),
        rate_ip_per_hour: text("RATE_IP_PER_HOUR"),
        rate_ip48_per_hour: text("RATE_IP48_PER_HOUR"),
        rate_client_per_hour: text("RATE_CLIENT_PER_HOUR"),
        rate_global_per_hour: text("RATE_GLOBAL_PER_HOUR"),
        max_open_suggestions: text("MAX_OPEN_SUGGESTIONS"),
        db_repo_owner: text("DB_REPO_OWNER"),
        db_repo_name: text("DB_REPO_NAME"),
        db_branch: text("DB_BRANCH"),
        db_limits: env
            .durable_object("DB_LIMITS")
            .ok()
            .map(|ns| Rc::new(Namespace(ns)) as Rc<dyn DurableObjectNamespace>),
        rate_db_ip_per_hour: text("RATE_DB_IP_PER_HOUR"),
        rate_db_ip48_per_hour: text("RATE_DB_IP48_PER_HOUR"),
        rate_db_client_per_hour: text("RATE_DB_CLIENT_PER_HOUR"),
        rate_db_global_per_hour: text("RATE_DB_GLOBAL_PER_HOUR"),
        rate_recomp_ip_per_hour: text("RATE_RECOMP_IP_PER_HOUR"),
        rate_recomp_ip48_per_hour: text("RATE_RECOMP_IP48_PER_HOUR"),
        rate_recomp_client_per_hour: text("RATE_RECOMP_CLIENT_PER_HOUR"),
        rate_recomp_global_per_hour: text("RATE_RECOMP_GLOBAL_PER_HOUR"),
        rate_recomp_turned_away_global_per_hour: text("RATE_RECOMP_TURNED_AWAY_GLOBAL_PER_HOUR"),
        max_open_recomp_suggestions: text("MAX_OPEN_RECOMP_SUGGESTIONS"),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The Worker's exports

/// The Durable Object class wrangler.toml names (binding DB_LIMITS, migration new_sqlite_classes): db_limiter.rs
/// `DbRateLimiter` over the object's own storage.
#[durable_object]
pub struct DbRateLimiter {
    limiter: crate::db_limiter::DbRateLimiter,
}

impl DurableObject for DbRateLimiter {
    fn new(state: State, _env: worker::Env) -> Self {
        Self {
            limiter: crate::db_limiter::DbRateLimiter::new(Rc::new(ObjectStorage(state.storage()))),
        }
    }

    async fn fetch(&self, request: Request) -> worker::Result<Response> {
        let request = http_request_of(request).await?;
        let response = self.limiter.fetch(&request).await.map_err(handler_error)?;
        worker_response_of(response)
    }
}

/// `export default { fetch(request, env) { return handle(request, env) } }`.
#[event(fetch)]
async fn fetch(request: Request, env: worker::Env, _ctx: Context) -> worker::Result<Response> {
    let request = http_request_of(request).await?;
    let response = handle(&request, &env_of(&env), None)
        .await
        .map_err(handler_error)?;
    worker_response_of(response)
}
