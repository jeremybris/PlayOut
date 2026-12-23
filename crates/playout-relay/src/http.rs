//! The requests and responses the relay handles and makes, and the seam its outgoing calls go through.
//!
//! The Worker spoke the Fetch API (`Request`, `Response`, `Headers`, the global `fetch`). The library keeps the
//! same shapes as plain data, so the same code runs natively (in the tests, against the fakes) and inside the
//! Worker (src/worker_entry.rs converts to and from the runtime's own types).
//!
//! PORT-NOTE: the seams of this crate (`Fetch`, `CounterStore`, the Durable Object traits, `Rs256Signer`) are
//! `?Send` and shared through `Rc`, not `Send + Sync` behind `Arc` as the app's are: a Worker is one thread, and
//! its runtime handles (KV, Durable Object stubs, `fetch`) are JavaScript objects that cannot cross threads.

use std::rc::Rc;

use async_trait::async_trait;
use serde_json::Value;

use crate::js;

/// Header names and values, names compared without regard to case (as `Headers` does).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    /// The value of a header, None when it is not there; several of one name are joined with ", ".
    pub fn get(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self
            .0
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.join(", "))
        }
    }

    /// Sets a header, replacing any of the same name.
    pub fn set(&mut self, name: &str, value: &str) {
        self.0.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.0.push((name.to_owned(), value.to_owned()));
    }

    /// Adds a header beside any of the same name.
    pub fn append(&mut self, name: &str, value: &str) {
        self.0.push((name.to_owned(), value.to_owned()));
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }
}

impl<N: AsRef<str>, V: AsRef<str>> FromIterator<(N, V)> for Headers {
    fn from_iter<I: IntoIterator<Item = (N, V)>>(pairs: I) -> Self {
        let mut headers = Headers::new();
        for (name, value) in pairs {
            headers.set(name.as_ref(), value.as_ref());
        }
        headers
    }
}

/// A request: one the relay received, or one it sends (to GitHub, to its Durable Object).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Headers,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn new(method: &str, url: &str) -> Self {
        Self {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: Headers::new(),
            body: None,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.set(name, value);
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// `await request.text()`: the body as UTF-8 text ('' without one).
    pub fn text(&self) -> String {
        js::utf8_decode(self.body.as_deref().unwrap_or_default())
    }

    /// `await request.json()`: the body as JSON, an error where it is not.
    pub fn json(&self) -> anyhow::Result<Value> {
        Ok(serde_json::from_str(&self.text())?)
    }
}

/// A response: one the relay answers with, or one it got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Headers::new(),
            body: body.into(),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.set(name, value);
        self
    }

    /// `response.ok`: a status from 200 to 299.
    pub fn ok(&self) -> bool {
        (200..=299).contains(&self.status)
    }

    /// `await response.text()`.
    pub fn text(&self) -> String {
        js::utf8_decode(&self.body)
    }

    /// `await response.json()`: the body as JSON, an error where it is not.
    pub fn json(&self) -> anyhow::Result<Value> {
        Ok(serde_json::from_str(&self.text())?)
    }
}

/// The `fetch` the relay's outgoing calls go through: the runtime's own in the Worker, a fake in the tests.
#[async_trait(?Send)]
pub trait Fetch {
    async fn fetch(&self, request: HttpRequest) -> anyhow::Result<HttpResponse>;
}

/// A shared [`Fetch`].
pub type FetchRef = Rc<dyn Fetch>;

/// The injected fetch, or the runtime's own (the global `fetch` of the TypeScript).
pub fn fetch_or_default(fetch: Option<&FetchRef>) -> FetchRef {
    fetch
        .cloned()
        .unwrap_or_else(crate::platform::default_fetch)
}
