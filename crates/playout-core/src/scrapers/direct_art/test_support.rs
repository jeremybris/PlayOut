// What the direct art tests share: a minimal game, settings and a routed fetch stub.
//
// PORT-NOTE: the originals come from scrapers/test-helpers.ts; the ones here are typed for this module's tests
// (a scripted request sees the transport's `FetchRequest`).

use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, Settings};
use serde_json::{json, Value};

use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, FetchResponse, RateLimiter};
use crate::scrapers::types::{ArtGame, ArtIds};

/// A minimal library game; the art sources read only `id`, `source`, `externalId` and `extra`.
pub fn fake_game(source: &str, external_id: &str, extra: Value) -> Game {
    serde_json::from_value(json!({
        "id": format!("{source}:{external_id}"),
        "source": source,
        "externalId": external_id,
        "platformId": source,
        "title": external_id,
        "sortTitle": external_id,
        "installed": false,
        "owned": true,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-02T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": extra
    }))
    .expect("a game")
}

/// `{ game: fakeGame(source, externalId), ids }`.
pub fn art_game(source: &str, external_id: &str, ids: ArtIds) -> ArtGame {
    ArtGame {
        game: fake_game(source, external_id, json!({})),
        ids,
    }
}

pub fn test_settings() -> Settings {
    default_settings()
}

/// `new RateLimiter(1000, 1000)`.
pub fn fast_limiter() -> Arc<RateLimiter> {
    Arc::new(RateLimiter::new(1000.0, Some(1000.0)))
}

/// What a route answers: a status and a JSON body (a text is sent as it is).
pub type Route = Box<dyn Fn(&FetchRequest) -> (u16, Value) + Send + Sync>;

/// A route that always answers this JSON with a 200.
pub fn answer(body: Value) -> Route {
    Box::new(move |_| (200, body.clone()))
}

/// The installed stub; dropping it puts the real transport back (`vi.unstubAllGlobals()`).
pub struct FetchStub {
    calls: Arc<Mutex<Vec<String>>>,
}

impl FetchStub {
    /// The requested URLs, in order.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

impl Drop for FetchStub {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// Stub `fetch` with routes keyed by URL prefix (longest match wins); unmatched URLs answer 404.
pub fn stub_fetch(routes: Vec<(String, Route)>) -> FetchStub {
    let mut routes = routes;
    routes.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        recorded.lock().push(request.url.clone());
        let (status, body) = routes
            .iter()
            .find(|(prefix, _)| request.url.starts_with(prefix.as_str()))
            .map_or_else(|| (404, json!("not found")), |(_, route)| route(&request));
        let response = FetchResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: match body {
                Value::String(text) => text.into_bytes(),
                other => other.to_string().into_bytes(),
            },
            ..Default::default()
        };
        async move { Ok(response) }.boxed()
    })));
    FetchStub { calls }
}
