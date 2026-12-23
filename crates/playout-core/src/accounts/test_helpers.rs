// Shared fakes for the account importer tests: a scripted auth window and a fetch stub keyed by URL.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::defaults::default_settings;
use serde_json::Value;

use super::types::{
    AccountContext, AuthPage, AuthPageContext, AuthRequestDetails, AuthValue, AuthWindow,
};
use crate::logger::Logger;

#[cfg(test)]
pub use fetch_stub::{request_body, stub_fetch, FetchAnswer, FetchMock, FetchRoute};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScriptedPage {
    pub url: String,
    /// Default: true.
    pub loaded: Option<bool>,
    /// What `execute_javascript` returns on this page.
    pub js: Option<Value>,
    /// `on_request` details fired while on this page.
    pub requests: Option<Vec<AuthRequestDetails>>,
}

/// An AuthWindow that replays the given navigation events and resolves with the first capture (or `None`).
pub struct ScriptedWindow {
    pages: Vec<ScriptedPage>,
    runs: AtomicUsize,
}

impl ScriptedWindow {
    /// How many times `run` was called.
    pub fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AuthWindow for ScriptedWindow {
    async fn run_erased(&self, page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        for scripted in &self.pages {
            for request in scripted.requests.iter().flatten() {
                if let Some(value) = page.on_request.as_ref().and_then(|f| f(request)) {
                    return Ok(Some(value));
                }
            }
            if let Some(on_navigate) = &page.on_navigate {
                // `undefined` when the page names no script result.
                let js = scripted.js.clone().unwrap_or(Value::Null);
                let ctx = AuthPageContext::new(
                    scripted.url.clone(),
                    scripted.loaded.unwrap_or(true),
                    Arc::new(move |_script: String| {
                        let js = js.clone();
                        Box::pin(async move { Ok(js) })
                    }),
                );
                if let Some(value) = on_navigate(ctx).await? {
                    return Ok(Some(value));
                }
            }
        }
        Ok(None)
    }
}

pub fn scripted_window(pages: Vec<ScriptedPage>) -> ScriptedWindow {
    ScriptedWindow {
        pages,
        runs: AtomicUsize::new(0),
    }
}

/// TS `silentLog`: a logger that writes nowhere.
pub fn silent_log() -> Logger {
    Logger::silent()
}

/// `hidden`: default `scripted_window(vec![])`.
pub fn context(hidden: Option<Arc<dyn AuthWindow>>) -> AccountContext {
    AccountContext {
        settings: default_settings(),
        log: silent_log(),
        hidden: hidden.unwrap_or_else(|| Arc::new(scripted_window(Vec::new()))),
    }
}

/// The fetch stub. PORT-NOTE: `vi.stubGlobal('fetch', mock)` is the HTTP module's own test seam
/// (`set_fetch_for_tests`), which exists in test builds only, so this part of the helpers does too.
#[cfg(test)]
mod fetch_stub {
    use std::sync::{Arc, Mutex, MutexGuard};

    use futures::FutureExt;
    use indexmap::IndexMap;
    use serde_json::Value;

    use crate::accounts::api::request_init;
    use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, FetchResponse, RequestInit};

    /// What a route answers; `None` from the route is a 404 "not found".
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct FetchAnswer {
        /// Default: 200.
        pub status: Option<u16>,
        /// A string is sent as it is, anything else as JSON; `None` is an empty body.
        pub body: Option<Value>,
        pub headers: Option<IndexMap<String, String>>,
    }

    /// TS `FetchRoute`.
    pub type FetchRoute = dyn Fn(&url::Url, &RequestInit) -> Option<FetchAnswer> + Send + Sync;

    /// The stub is one for the whole process (as `globalThis.fetch` was for a test file): tests that stub it
    /// run one after the other.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// The installed stub: the calls it saw (URL and request). Dropping it removes the stub
    /// (`vi.unstubAllGlobals()`).
    pub struct FetchMock {
        calls: Arc<Mutex<Vec<(String, RequestInit)>>>,
        _serial: MutexGuard<'static, ()>,
    }

    impl FetchMock {
        /// `mock.mock.calls`: the URL and the init of every request, in order.
        pub fn calls(&self) -> Vec<(String, RequestInit)> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl Drop for FetchMock {
        fn drop(&mut self) {
            set_fetch_for_tests(None);
        }
    }

    /// Stub `fetch` with a router; returns the mock so tests can inspect the calls. Drop the mock before stubbing
    /// again in the same test.
    pub fn stub_fetch(
        route: impl Fn(&url::Url, &RequestInit) -> Option<FetchAnswer> + Send + Sync + 'static,
    ) -> FetchMock {
        let serial = SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let calls: Arc<Mutex<Vec<(String, RequestInit)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
            let headers: Vec<(&str, &str)> = request
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let body = request
                .body
                .as_ref()
                .map(|body| String::from_utf8_lossy(body.as_ref()).into_owned());
            let init = request_init(Some(request.method.as_str()), &headers, body);
            recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((request.url.to_string(), init.clone()));
            let answer = url::Url::parse(request.url.as_ref())
                .ok()
                .and_then(|url| route(&url, &init));
            let response = match answer {
                None => FetchResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: b"not found".to_vec(),
                    ..Default::default()
                },
                Some(answer) => {
                    let body = match answer.body {
                        None => String::new(),
                        Some(Value::String(text)) => text,
                        Some(other) => other.to_string(),
                    };
                    let mut headers: IndexMap<String, String> = IndexMap::from([(
                        "content-type".to_string(),
                        "application/json".to_string(),
                    )]);
                    headers.extend(answer.headers.unwrap_or_default());
                    FetchResponse {
                        status: answer.status.unwrap_or(200),
                        headers: headers.into_iter().collect(),
                        body: body.into_bytes(),
                        ..Default::default()
                    }
                }
            };
            async move { Ok(response) }.boxed()
        })));
        FetchMock {
            calls,
            _serial: serial,
        }
    }

    /// The text of a request body, whatever the request type keeps it as.
    trait BodyText {
        fn body_text(&self) -> String;
    }

    impl BodyText for String {
        fn body_text(&self) -> String {
            self.clone()
        }
    }

    impl BodyText for Vec<u8> {
        fn body_text(&self) -> String {
            String::from_utf8_lossy(self).into_owned()
        }
    }

    impl BodyText for bytes::Bytes {
        fn body_text(&self) -> String {
            String::from_utf8_lossy(self).into_owned()
        }
    }

    /// `typeof init?.body === 'string' ? init.body : ''`.
    pub fn request_body(init: Option<&RequestInit>) -> String {
        init.and_then(|init| init.body.as_ref())
            .map(BodyText::body_text)
            .unwrap_or_default()
    }
}
