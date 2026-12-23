//! Port of `src/main/metadata-cloud/service.test.ts`: the metadata cloud service against a fake fetch (no network),
//! a temp folder and a fake safeStorage.
//!
//! As in the TS tests, `Ctx::edit` calls the hook the service gave the library (`library.hook!(game, key, edit,
//! change)`).
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use chrono::{SecondsFormat, TimeZone, Utc};
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, Stream, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::MetadataSuggestionAction;
use playout_shared::metadata_cloud::{
    MetadataCloudConfigPatch, MetadataCloudNotice, MetadataCloudNoticeKind, MetadataCloudStatus,
    MetadataQueueLimit, MetadataTokenState,
};
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField};
use playout_shared::recomp::{AddedRecompState, RecompSendResult};
use playout_shared::types::{Game, PlayOutEvent};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::files::MAX_QUEUED;
use super::github::{from_base64, to_base64, Fetch, FetchRequest, FetchResponse};
use super::service::{
    read_text_within, CloudLibrary, MetadataCloudDeps, MetadataCloudService, SubmitRecompOptions,
    QUEUE_RATE_LIMIT_MARGIN_MS, QUEUE_RETRY_MS,
};
use crate::accounts::token_store::TokenCrypto;
use crate::events::EventBus;
use crate::logger::Logger;
use crate::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use crate::services::library_service::{MetadataEditChange, MetadataEditedHook};

const TOKEN: &str = "github_pat_TESTONLY_0123456789";
const ALL_URL: &str = "https://raw.test/all.json";
const API: &str = "https://api.github.com/repos/jeremybris/PlayOut-metadata";

/// Reversible fake of safeStorage: "encrypts" by reversing and prefixing.
struct FakeCrypto;

impl TokenCrypto for FakeCrypto {
    fn is_encryption_available(&self) -> bool {
        true
    }

    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
        let reversed: String = plain_text.chars().rev().collect();
        Ok(format!("enc:{reversed}").into_bytes())
    }

    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
        let text = String::from_utf8_lossy(encrypted);
        match text.strip_prefix("enc:") {
            Some(rest) => Ok(rest.chars().rev().collect()),
            None => anyhow::bail!("bad blob"),
        }
    }
}

#[derive(Debug, Clone)]
struct Call {
    url: String,
    method: String,
    headers: IndexMap<String, String>,
    body: Option<Value>,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// `(c.body as { ... })[name]` as text ('' when it is not text).
    fn body_text(&self, name: &str) -> String {
        self.body
            .as_ref()
            .and_then(|body| body.get(name))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

type Answer = BoxFuture<'static, Option<FetchResponse>>;
type Route = Arc<dyn Fn(&Call) -> Answer + Send + Sync>;

/// A route that answers at once.
fn route(f: impl Fn(&Call) -> Option<FetchResponse> + Send + Sync + 'static) -> Route {
    Arc::new(move |call: &Call| futures::future::ready(f(call)).boxed())
}

/// A route that may take its time.
fn slow_route(f: impl Fn(&Call) -> Answer + Send + Sync + 'static) -> Route {
    Arc::new(f)
}

fn res(body: Value, status: u16) -> FetchResponse {
    FetchResponse::json(status, &body)
}

fn ok(body: Value) -> Option<FetchResponse> {
    Some(res(body, 200))
}

fn fake_fetch(routes: Arc<Mutex<Vec<Route>>>, calls: Arc<Mutex<Vec<Call>>>) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        let call = Call {
            url: request.url.clone(),
            method: request.method.clone(),
            headers: request.headers.clone(),
            body: request
                .body
                .as_deref()
                .map(|body| serde_json::from_str(body).expect("a JSON body")),
        };
        calls.lock().push(call.clone());
        let routes = routes.clone();
        async move {
            // As fetch: never answered within the call that made the request.
            tokio::task::yield_now().await;
            let mut index = 0;
            loop {
                let next = routes.lock().get(index).cloned();
                let Some(next) = next else {
                    break;
                };
                if let Some(found) = next(&call).await {
                    return Ok(found);
                }
                index += 1;
            }
            anyhow::bail!("offline: {} {}", call.method, call.url)
        }
        .boxed()
    })
}

fn game(id: &str, app_id: i64, user: Value) -> Game {
    serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": app_id.to_string(),
        "platformId": "pc",
        "title": format!("Game {app_id}"),
        "sortTitle": format!("game {app_id}"),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{app_id}") },
        "tracking": { "mode": "none" },
        "favorite": false,
        "hidden": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": user
    }))
    .expect("a game")
}

#[derive(Default)]
struct FakeLibrary {
    list: Mutex<Vec<Game>>,
    hook: Mutex<Option<MetadataEditedHook>>,
    cleared: Mutex<Vec<(String, Option<Vec<MetadataEditField>>)>>,
    remote_tidied: Mutex<Vec<(String, MetadataEdit)>>,
}

impl FakeLibrary {
    fn at(&self, index: usize) -> Game {
        self.list.lock()[index].clone()
    }

    fn set_user(&self, index: usize, user: Value) {
        self.list.lock()[index].user = serde_json::from_value(user).expect("user data");
    }

    /// `library.cleared` as JSON: `[{ id, fields }]`.
    fn cleared(&self) -> Value {
        Value::Array(
            self.cleared
                .lock()
                .iter()
                .map(|(id, fields)| json!({ "id": id, "fields": fields }))
                .collect(),
        )
    }

    /// `library.remoteTidied` as JSON: `[{ key, fields }]`.
    fn remote_tidied(&self) -> Value {
        Value::Array(
            self.remote_tidied
                .lock()
                .iter()
                .map(|(key, fields)| json!({ "key": key, "fields": fields }))
                .collect(),
        )
    }
}

impl CloudLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.list.lock().clone()
    }

    fn set_metadata_edited_hook(&self, hook: Option<MetadataEditedHook>) {
        *self.hook.lock() = hook;
    }

    fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.cleared
            .lock()
            .push((id.to_string(), fields.map(<[MetadataEditField]>::to_vec)));
        let mut list = self.list.lock();
        let Some(found) = list.iter_mut().find(|g| g.id == id) else {
            anyhow::bail!("Unknown game {id}");
        };
        let mut edits = found.user.metadata_edits.clone().unwrap_or_default();
        for field in fields.unwrap_or(&[]) {
            edits.clear(*field);
        }
        found.user.metadata_edits = Some(edits);
        Ok(found.clone())
    }

    fn tidy_remote_metadata_edit(&self, key: &str, fields: &MetadataEdit) -> anyhow::Result<()> {
        self.remote_tidied
            .lock()
            .push((key.to_string(), fields.clone()));
        Ok(())
    }
}

/// `Date.parse('2026-11-16T12:00:00.000Z')`.
fn start_ms() -> i64 {
    Utc.with_ymd_and_hms(2026, 11, 16, 12, 0, 0)
        .single()
        .expect("a date")
        .timestamp_millis()
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .expect("a date")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A value as JSON, for the TS `toEqual` on plain objects.
fn j<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializable")
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).expect("the file")).expect("JSON")
}

/// `{ set }`: what set_metadata_edit saved.
fn set(fields: Value) -> MetadataEditChange {
    MetadataEditChange {
        set: Some(serde_json::from_value(fields).expect("an edit")),
        cleared: None,
    }
}

/// `{ cleared }`: the fields clear_metadata_edit removed.
fn cleared(fields: &[MetadataEditField]) -> MetadataEditChange {
    MetadataEditChange {
        set: None,
        cleared: Some(fields.to_vec()),
    }
}

fn token_patch(token: &str) -> MetadataCloudConfigPatch {
    MetadataCloudConfigPatch {
        token: Some(Some(token.to_string())),
        ..Default::default()
    }
}

fn relay_patch(url: &str) -> MetadataCloudConfigPatch {
    MetadataCloudConfigPatch {
        relay_url: Some(url.to_string()),
        ..Default::default()
    }
}

fn suggest_patch(on: bool) -> MetadataCloudConfigPatch {
    MetadataCloudConfigPatch {
        suggest_edits: Some(on),
        ..Default::default()
    }
}

/// What `beforeEach` set up, and the module's variables.
struct Ctx {
    temp: TempDir,
    calls: Arc<Mutex<Vec<Call>>>,
    routes: Arc<Mutex<Vec<Route>>>,
    notices: Arc<Mutex<Vec<MetadataCloudNotice>>>,
    statuses: Arc<Mutex<Vec<MetadataCloudStatus>>>,
    overlay: Mutex<Arc<MetadataCloudOverlay>>,
    library: Arc<FakeLibrary>,
    service: Mutex<Option<Arc<MetadataCloudService>>>,
    /// The service's clock (tests move it on).
    clock: Arc<AtomicI64>,
}

impl Ctx {
    fn new() -> Self {
        let library = FakeLibrary::default();
        *library.list.lock() = vec![
            game("steam:620", 620, json!({})),
            game("steam:400", 400, json!({})),
        ];
        Ctx {
            temp: tempfile::Builder::new()
                .prefix("playout-cloud-")
                .tempdir()
                .expect("a temp folder"),
            calls: Arc::new(Mutex::new(Vec::new())),
            routes: Arc::new(Mutex::new(Vec::new())),
            notices: Arc::new(Mutex::new(Vec::new())),
            statuses: Arc::new(Mutex::new(Vec::new())),
            overlay: Mutex::new(Arc::new(MetadataCloudOverlay::new())),
            library: Arc::new(library),
            service: Mutex::new(None),
            clock: Arc::new(AtomicI64::new(start_ms())),
        }
    }

    fn dir(&self) -> PathBuf {
        self.temp.path().to_path_buf()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn write(&self, name: &str, content: &Value) {
        std::fs::create_dir_all(self.temp.path()).expect("the folder");
        std::fs::write(self.file(name), content.to_string()).expect("written");
    }

    fn create(&self) -> Arc<MetadataCloudService> {
        let notices = self.notices.clone();
        let statuses = self.statuses.clone();
        let clock = self.clock.clone();
        let events = EventBus::with_broadcast(move |_channel, event| match event {
            PlayOutEvent::MetadataCloudNotice(notice) => notices.lock().push(notice.clone()),
            PlayOutEvent::MetadataCloudStatus(status) => statuses.lock().push(status.clone()),
            _ => {}
        });
        let service = Arc::new(MetadataCloudService::new(MetadataCloudDeps {
            dir: self.dir(),
            overlay: self.overlay.lock().clone(),
            library: self.library.clone(),
            events: Arc::new(events),
            log: Logger::silent(),
            app_version: "0.1.138".to_string(),
            fetch: Some(fake_fetch(self.routes.clone(), self.calls.clone())),
            crypto: Some(Arc::new(FakeCrypto)),
            now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
            all_json_url: Some(ALL_URL.to_string()),
            debounce_ms: Some(0),
        }));
        *self.service.lock() = Some(service.clone());
        service
    }

    /// `afterEach`.
    async fn finish(&self) {
        let service = self.service.lock().take();
        if let Some(service) = service {
            service.dispose().await;
        }
    }

    fn push(&self, route: Route) {
        self.routes.lock().push(route);
    }

    fn unshift(&self, route: Route) {
        self.routes.lock().insert(0, route);
    }

    fn offline(&self) {
        self.routes.lock().clear();
    }

    fn now(&self) -> i64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn tick(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn calls_to(&self, url: &str) -> Vec<Call> {
        self.calls().into_iter().filter(|c| c.url == url).collect()
    }

    fn puts(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method == "PUT")
            .collect()
    }

    fn notices(&self) -> Vec<MetadataCloudNotice> {
        self.notices.lock().clone()
    }

    /// `notices.at(-1)`.
    fn last_notice(&self) -> MetadataCloudNotice {
        self.notices.lock().last().cloned().expect("a notice")
    }

    /// `overlay.get(key)` as JSON (null: the cloud has none).
    fn cloud(&self, key: &str) -> Value {
        j(&self.overlay.lock().get(Some(key)))
    }

    /// `library.hook!(game, key, edit, change)`.
    fn edit(&self, game: &Game, key: &str, change: MetadataEditChange) -> BoxFuture<'static, ()> {
        let hook = self.library.hook.lock().clone();
        let hook = hook.expect("the service hooked the library's edits");
        hook(game, Some(key), &MetadataEdit::default(), &change)
            .map(|saved| saved.expect("the hook never fails"))
            .boxed()
    }
}

/// all.json with `games` (and `extra`'s keys), answering 304 to its own ETag.
fn all_json(games: Value, extra: Value, etag: &str) -> Route {
    let etag = etag.to_string();
    route(move |c| {
        if c.url != ALL_URL {
            return None;
        }
        if c.header("If-None-Match") == Some(etag.as_str()) {
            return Some(FetchResponse::empty(304));
        }
        let mut body = json!({ "generatedAt": "2026-11-16T10:00:00Z", "games": games });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                body.insert(key.clone(), value.clone());
            }
        }
        Some(res(body, 200).with_header("ETag", &etag))
    })
}

fn all_games(games: Value) -> Route {
    all_json(games, json!({}), "\"v1\"")
}

/// GitHub's token check: the account and write access to the repository.
fn token_ok() -> Route {
    route(|c| {
        if c.url == "https://api.github.com/user" {
            return ok(json!({ "login": "jeremybris" }));
        }
        if c.url == API && c.method == "GET" {
            return ok(json!({ "permissions": { "push": true } }));
        }
        None
    })
}

/// path -> (text, sha) on main.
type Files = Arc<Mutex<IndexMap<String, (String, String)>>>;

fn files(entries: &[(&str, Value, &str)]) -> Files {
    Arc::new(Mutex::new(
        entries
            .iter()
            .map(|(path, content, sha)| (path.to_string(), (content.to_string(), sha.to_string())))
            .collect(),
    ))
}

fn file_json(files: &Files, path: &str) -> Value {
    let text = files.lock().get(path).expect("the file").0.clone();
    serde_json::from_str(&text).expect("JSON")
}

fn repo_answer(files: &Files, counter: &AtomicUsize, c: &Call) -> Option<FetchResponse> {
    static CONTENTS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"/contents/([^?]+)(?:\?ref=(.*))?$").expect("static regex")
    });
    let rest = c.url.strip_prefix(API)?;
    let found = CONTENTS.captures(rest)?;
    let path = percent_encoding::percent_decode_str(&found[1])
        .decode_utf8_lossy()
        .into_owned();
    if c.method == "GET" {
        let file = files.lock().get(&path).cloned();
        return Some(match file {
            Some((text, sha)) => res(
                json!({ "content": to_base64(&text), "encoding": "base64", "sha": sha }),
                200,
            ),
            None => res(json!({ "message": "Not Found" }), 404),
        });
    }
    if c.method == "PUT" {
        let mut files = files.lock();
        let existing = files.get(&path).cloned();
        let sha = c
            .body
            .as_ref()
            .and_then(|b| b.get("sha"))
            .and_then(Value::as_str);
        if let Some((_, current)) = &existing {
            if sha != Some(current.as_str()) {
                return Some(res(json!({ "message": "sha mismatch" }), 409));
            }
        }
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        files.insert(
            path,
            (from_base64(&c.body_text("content")), format!("sha{n}")),
        );
        return Some(res(
            json!({ "content": {} }),
            if existing.is_some() { 200 } else { 201 },
        ));
    }
    None
}

/// A fake repository: path -> { text, sha } on main; PUTs write it.
fn repo(files: &Files) -> Route {
    let files = files.clone();
    let counter = AtomicUsize::new(0);
    route(move |c| repo_answer(&files, &counter, c))
}

/// `setImmediate` a few times: everything that can go on without the test does.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

/// A promise and the function that settles it.
fn gate() -> (Shared<BoxFuture<'static, ()>>, oneshot::Sender<()>) {
    let (open, wait) = oneshot::channel::<()>();
    (wait.map(|_| ()).boxed().shared(), open)
}

mod read_text_within_tests {
    use super::*;

    /// A body sent in chunks with no Content-Length; counts the chunks handed out and whether it was cancelled.
    struct Chunked {
        chunks: VecDeque<Vec<u8>>,
        pulled: Arc<AtomicUsize>,
        cancelled: Arc<AtomicBool>,
        ended: bool,
    }

    impl Stream for Chunked {
        type Item = anyhow::Result<Bytes>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    self.pulled.fetch_add(1, Ordering::SeqCst);
                    Poll::Ready(Some(Ok(Bytes::from(chunk))))
                }
                None => {
                    self.ended = true;
                    Poll::Ready(None)
                }
            }
        }
    }

    impl Drop for Chunked {
        fn drop(&mut self) {
            if !self.ended {
                self.cancelled.store(true, Ordering::SeqCst);
            }
        }
    }

    fn chunked(chunks: Vec<Vec<u8>>) -> (FetchResponse, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let pulled = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicBool::new(false));
        let body = Chunked {
            chunks: chunks.into(),
            pulled: pulled.clone(),
            cancelled: cancelled.clone(),
            ended: false,
        };
        let mut response = FetchResponse::empty(200);
        response.body = Some(body.boxed());
        (response, pulled, cancelled)
    }

    #[tokio::test]
    async fn reads_a_body_within_the_limit_a_character_split_across_chunks_included() {
        let text = "{\"title\":\"Pokémon – 日本語\"}";
        let whole = text.as_bytes();
        let (mut response, _, _) = chunked(vec![
            whole[..15].to_vec(),
            whole[15..16].to_vec(),
            whole[16..].to_vec(),
        ]);
        assert_eq!(
            read_text_within(&mut response, whole.len()).await.unwrap(),
            Some(text.to_string())
        );
        assert_eq!(
            read_text_within(&mut FetchResponse::empty(200), 10)
                .await
                .unwrap(),
            Some(String::new())
        );
    }

    #[tokio::test]
    async fn measures_bytes_not_utf_16_units() {
        // 40 characters, 120 bytes: under a limit of 100 by `length`, over it on the wire.
        let text = "€".repeat(40);
        assert_eq!(
            read_text_within(&mut FetchResponse::new(200, text.clone()), 100)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            read_text_within(&mut FetchResponse::new(200, text.clone()), 120)
                .await
                .unwrap(),
            Some(text)
        );
    }

    #[tokio::test]
    async fn stops_downloading_at_the_limit_when_no_content_length_announced_the_size() {
        let (mut response, pulled, cancelled) =
            chunked((0..50).map(|_| "x".repeat(10).into_bytes()).collect());
        assert_eq!(response.header("content-length"), None);
        assert_eq!(read_text_within(&mut response, 25).await.unwrap(), None);
        assert!(cancelled.load(Ordering::SeqCst));
        // 3 chunks pass the limit; the other 47 were never asked for.
        assert!(pulled.load(Ordering::SeqCst) <= 4);
    }
}

mod all_json_tests {
    use super::*;

    #[tokio::test]
    async fn shows_the_cached_cloud_at_once_then_downloads_all_json_and_caches_it_with_its_etag() {
        let ctx = Ctx::new();
        ctx.write(
            "cache.json",
            &json!({
                "version": 1,
                "etag": "\"v0\"",
                "games": { "steam-620": { "genres": ["Old"] } },
                "recomps": []
            }),
        );
        ctx.push(all_games(json!({
            "steam-620": { "genres": ["Puzzle"] },
            "steam-1": { "title": "X" }
        })));
        let s = ctx.create();
        s.start().await.unwrap();
        // the cached entry was applied before the download answered
        assert_eq!(ctx.calls()[0].header("If-None-Match"), Some("\"v0\""));
        s.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        let status = s.status();
        assert_eq!(status.cloud_games, 2);
        assert_eq!(status.library_games, 1);
        assert_eq!(status.last_error, None);
        s.dispose().await;
        let cache = read_json(&ctx.file("cache.json"));
        assert_eq!(cache["etag"], json!("\"v1\""));
        let keys: Vec<&String> = cache["games"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["steam-620", "steam-1"]);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_the_cloud_on_304_and_on_failure_offline_and_an_empty_repository_is_an_empty_cloud(
    ) {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({ "steam-620": { "genres": ["Puzzle"] } })));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        s.sync().await; // 304
        assert_eq!(
            ctx.calls_to(ALL_URL)
                .last()
                .unwrap()
                .header("If-None-Match"),
            Some("\"v1\"")
        );
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        ctx.offline();
        let status = s.sync().await;
        assert!(status
            .last_error
            .unwrap_or_default()
            .contains("could not be reached"));
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        ctx.push(route(|c| {
            (c.url == ALL_URL).then(|| res(json!({ "message": "nope" }), 404))
        }));
        assert_eq!(s.sync().await.last_error, None);
        assert_eq!(ctx.overlay.lock().size(), 0);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn drops_malformed_entries_and_reads_the_relay_the_repository_announces() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({ "steam-620": { "localPlayers": "four" }, "steam-400": { "localPlayers": 4 } }),
            json!({ "relayUrl": "https://relay.test/suggest" }),
            "\"v1\"",
        ));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        assert!(!ctx.overlay.lock().has("steam-620"));
        assert_eq!(ctx.cloud("steam-400"), json!({ "localPlayers": 4 }));
        assert_eq!(s.status().shared_relay_url, "https://relay.test");
        ctx.finish().await;
    }
}

mod owner_token {
    use super::*;

    #[tokio::test]
    async fn stores_the_token_encrypted_checks_it_and_never_puts_it_in_a_url() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        let s = ctx.create();
        s.start().await.unwrap();
        let status = s.set_config(token_patch(TOKEN)).await.unwrap();
        assert!(status.owner);
        assert_eq!(status.token.state, MetadataTokenState::Ok);
        assert_eq!(status.token.login.as_deref(), Some("jeremybris"));
        assert!(!j(&status).to_string().contains(TOKEN));
        for c in ctx.calls() {
            assert!(!c.url.contains(TOKEN));
        }
        let user = ctx
            .calls()
            .into_iter()
            .find(|c| c.url.ends_with("/user"))
            .unwrap();
        assert_eq!(
            user.header("Authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        s.dispose().await;
        let file = std::fs::read_to_string(ctx.file("config.json")).unwrap();
        assert!(!file.contains(TOKEN));
        assert!(file.contains("encrypted"));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn reports_a_refused_token_and_one_without_write_access() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        ctx.push(route(|c| {
            c.url
                .ends_with("/user")
                .then(|| res(json!({ "message": "Bad credentials" }), 401))
        }));
        let s = ctx.create();
        s.start().await.unwrap();
        assert_eq!(
            s.set_config(token_patch(TOKEN)).await.unwrap().token.state,
            MetadataTokenState::Invalid
        );
        ctx.routes.lock()[1] = route(|c| {
            if c.url.ends_with("/user") {
                return ok(json!({ "login": "someone" }));
            }
            if c.url == API {
                return ok(json!({ "permissions": { "push": false } }));
            }
            None
        });
        let status = s.check_token().await;
        assert_eq!(status.token.state, MetadataTokenState::NoAccess);
        assert!(!status.owner);
        assert_eq!(
            s.set_config(token_patch("")).await.unwrap().token.state,
            MetadataTokenState::None
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn refuses_a_relay_url_that_is_not_https() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        let refused = s
            .set_config(relay_patch("http://relay.test"))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("https"));
        assert_eq!(
            s.set_config(relay_patch("https://relay.test/health/"))
                .await
                .unwrap()
                .relay_url,
            "https://relay.test"
        );
        ctx.finish().await;
    }
}

mod owner_publish {
    use super::*;

    #[tokio::test]
    async fn merges_the_saved_fields_onto_games_key_json_shows_them_at_once_and_tidies_the_local_edit_once_all_json_has_it(
    ) {
        let ctx = Ctx::new();
        let files = files(&[(
            "games/steam-620.json",
            json!({ "key": "steam-620", "title": "Portal 2", "fields": { "hltb": { "main": 8 } } }),
            "abc",
        )]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        ctx.library
            .set_user(0, json!({ "metadataEdits": { "genres": ["Puzzle"] } }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        let put = ctx.puts().into_iter().next().unwrap();
        assert_eq!(put.url, format!("{API}/contents/games/steam-620.json"));
        assert_eq!(put.body_text("sha"), "abc");
        let written = file_json(&files, "games/steam-620.json");
        assert_eq!(written["title"], json!("Portal 2"));
        assert_eq!(
            written["fields"],
            json!({ "hltb": { "main": 8 }, "genres": ["Puzzle"] })
        );
        assert_eq!(ctx.cloud("steam-620"), written["fields"]);
        // the local edit stays until a downloaded all.json carries the publish
        assert_eq!(ctx.library.cleared(), json!([]));
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Published);
        ctx.unshift(all_json(
            json!({ "steam-620": written["fields"] }),
            json!({}),
            "\"v2\"",
        ));
        s.sync().await;
        assert_eq!(
            ctx.library.cleared(),
            json!([{ "id": "steam:620", "fields": ["genres"] }])
        );
        assert_eq!(s.status().last_error, None);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_parts_of_the_file_this_build_does_not_know_when_it_publishes_another_field() {
        let ctx = Ctx::new();
        let files = files(&[(
            "games/steam-620.json",
            json!({
                "key": "steam-620",
                "title": "Portal 2",
                "fields": {
                    "controls": { "controller": "full", "vr": "supported", "keyboard": true, "future": "x" },
                    "someLaterField": { "a": 1 }
                }
            }),
            "abc",
        )]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        let written = file_json(&files, "games/steam-620.json");
        // the untouched controls keep their raw JSON (with keys this build strips) and an unknown field stays
        assert_eq!(
            written["fields"],
            json!({
                "controls": { "controller": "full", "vr": "supported", "keyboard": true, "future": "x" },
                "someLaterField": { "a": 1 },
                "genres": ["Puzzle"]
            })
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn tidies_the_owners_edit_of_a_host_only_game_too_once_all_json_carries_the_publish() {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        // A host-only game: nothing in this PC's library has the key.
        ctx.library.list.lock().clear();
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        let host = game("remote:host-1:steam:999", 999, json!({}));
        ctx.edit(&host, "steam-999", set(json!({ "description": "D1" })))
            .await;
        assert_eq!(ctx.cloud("steam-999"), json!({ "description": "D1" }));
        assert_eq!(ctx.library.remote_tidied(), json!([]));
        ctx.unshift(all_json(
            json!({ "steam-999": { "description": "D1" } }),
            json!({}),
            "\"v2\"",
        ));
        s.sync().await;
        assert_eq!(
            ctx.library.remote_tidied(),
            json!([{ "key": "steam-999", "fields": { "description": "D1" } }])
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_a_publish_over_an_older_all_json_and_a_404_until_one_carries_it() {
        let ctx = Ctx::new();
        let files = files(&[]);
        // (games, generatedAt, missing)
        let cloud = Arc::new(Mutex::new((
            json!({ "steam-400": { "genres": ["Old"] } }),
            "2026-11-16T10:00:00Z".to_string(),
            false,
        )));
        let state = cloud.clone();
        ctx.push(route(move |c| {
            if c.url != ALL_URL {
                return None;
            }
            let (games, generated_at, missing) = state.lock().clone();
            if missing {
                return Some(res(json!({ "message": "Not Found" }), 404));
            }
            let etag = format!("\"{}\"", games.to_string().len());
            Some(
                res(json!({ "generatedAt": generated_at, "games": games }), 200)
                    .with_header("ETag", &etag),
            )
        }));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        ctx.library
            .set_user(0, json!({ "metadataEdits": { "genres": ["Puzzle"] } }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        // an all.json built before the publish: the publish stays laid over it
        s.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        assert_eq!(ctx.cloud("steam-400"), json!({ "genres": ["Old"] }));
        cloud.lock().2 = true;
        s.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        assert_eq!(ctx.library.cleared(), json!([]));
        // survives a restart (kept in cache.json)
        s.dispose().await;
        *ctx.overlay.lock() = Arc::new(MetadataCloudOverlay::new());
        let again = ctx.create();
        ctx.offline();
        again.start().await.unwrap();
        settle().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        let state = cloud.clone();
        ctx.push(route(move |c| {
            if c.url != ALL_URL {
                return None;
            }
            let (games, generated_at, _) = state.lock().clone();
            Some(
                res(json!({ "generatedAt": generated_at, "games": games }), 200)
                    .with_header("ETag", "\"z\""),
            )
        }));
        {
            let mut cloud = cloud.lock();
            cloud.0 = json!({ "steam-620": { "genres": ["Puzzle"] } });
            cloud.1 = "2026-11-16T12:05:00Z".to_string();
        }
        again.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        assert_eq!(
            ctx.library.cleared(),
            json!([{ "id": "steam:620", "fields": ["genres"] }])
        );
        again.dispose().await;
        let cache = read_json(&ctx.file("cache.json"));
        assert!(cache.get("pending").is_none());
        ctx.finish().await;
    }

    #[tokio::test]
    async fn gives_a_pending_publish_up_when_an_all_json_built_well_after_it_does_not_carry_it() {
        let ctx = Ctx::new();
        let files = files(&[]);
        let generated_at = Arc::new(Mutex::new("2026-11-16T10:00:00Z".to_string()));
        let state = generated_at.clone();
        ctx.push(route(move |c| {
            (c.url == ALL_URL).then(|| {
                res(
                    json!({
                        "generatedAt": state.lock().clone(),
                        "games": { "steam-620": { "genres": ["Other"] } }
                    }),
                    200,
                )
            })
        }));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        s.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        *generated_at.lock() = "2026-11-16T13:00:00Z".to_string();
        s.sync().await;
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Other"] }));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn creates_a_new_file_and_queues_the_edit_when_github_cannot_be_reached() {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(1),
            "steam-400",
            set(json!({ "localPlayers": 2 })),
        )
        .await;
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Queued);
        assert_eq!(s.status().queued, 1);
        ctx.push(repo(&files));
        s.flush_queue(false).await;
        let written = file_json(&files, "games/steam-400.json");
        assert_eq!(written["key"], json!("steam-400"));
        assert_eq!(written["title"], json!("Game 400"));
        assert_eq!(written["fields"], json!({ "localPlayers": 2 }));
        assert_eq!(s.status().queued, 0);
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Published);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn never_publishes_an_empty_title() {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        let before = ctx.calls().len();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "title": "  " })),
        )
        .await;
        assert_eq!(ctx.calls().len(), before);
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "title": "", "localPlayers": 2 })),
        )
        .await;
        assert_eq!(
            file_json(&files, "games/steam-620.json")["fields"],
            json!({ "localPlayers": 2 })
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn sends_nothing_for_a_removed_edit() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        let before = ctx.calls().len();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            cleared(&[MetadataEditField::Genres]),
        )
        .await;
        assert_eq!(ctx.calls().len(), before);
        assert_eq!(ctx.notices(), vec![]);
        ctx.finish().await;
    }
}

mod everyone_else_suggest {
    use super::*;

    const SUGGEST: &str = "https://relay.test/suggest";

    /// The relay accepting every suggestion.
    fn relay_accepts(number: i64) -> Route {
        route(move |c| {
            (c.url == SUGGEST).then(|| {
                res(
                    json!({ "ok": true, "pr": { "number": number, "url": format!("https://github.com/x/pull/{number}") } }),
                    200,
                )
            })
        })
    }

    fn local_players(n: i64) -> MetadataEditChange {
        set(json!({ "localPlayers": n }))
    }

    #[tokio::test]
    async fn queues_without_a_relay_then_suggests_through_it_once_one_is_set() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Queued);
        assert!(ctx.last_notice().message.contains("will be suggested"));
        // a second edit of the same game joins the waiting one
        ctx.edit(&ctx.library.at(0), "steam-620", local_players(2))
            .await;
        assert_eq!(s.status().queued, 1);

        ctx.push(relay_accepts(3));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        s.flush_queue(false).await;
        let post = ctx.calls_to(SUGGEST).into_iter().next().unwrap();
        assert_eq!(post.method, "POST");
        let body = post.body.clone().unwrap();
        assert_eq!(body["key"], json!("steam-620"));
        assert_eq!(body["title"], json!("Game 620"));
        assert_eq!(
            body["fields"],
            json!({ "genres": ["Puzzle"], "localPlayers": 2 })
        );
        assert_eq!(body["appVersion"], json!("0.1.138"));
        assert!(Regex::new(r"^[A-Za-z0-9_-]{8,64}$")
            .unwrap()
            .is_match(&post.body_text("clientId")));
        assert_eq!(post.header("Authorization"), None);
        assert_eq!(s.status().queued, 0);
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Suggested);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn sends_a_review_score_without_its_local_only_gmr_source() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({}),
            json!({ "relayUrl": "https://relay.test" }),
            "\"v1\"",
        ));
        ctx.push(relay_accepts(4));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "reviewScore": { "score": 93, "source": "gmr" } })),
        )
        .await;
        settle().await;
        let post = ctx.calls_to(SUGGEST).into_iter().next().unwrap();
        assert_eq!(
            post.body.unwrap()["fields"],
            json!({ "reviewScore": { "score": 93 } })
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn suggests_at_once_through_the_shared_relay_keeps_it_on_503_drops_it_on_400() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({}),
            json!({ "relayUrl": "https://relay.test" }),
            "\"v1\"",
        ));
        let answer = Arc::new(AtomicUsize::new(503));
        let state = answer.clone();
        ctx.push(route(move |c| {
            (c.url == SUGGEST).then(|| {
                res(
                    json!({ "ok": false, "error": "bad field" }),
                    state.load(Ordering::SeqCst) as u16,
                )
            })
        }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["A"] })),
        )
        .await;
        assert_eq!(s.status().queued, 1);
        answer.store(400, Ordering::SeqCst);
        s.flush_queue(false).await;
        assert_eq!(s.status().queued, 0);
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Error);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_waiting_edits_however_often_they_fail_only_the_oldest_go_when_too_many_wait() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        for _ in 0..60 {
            s.flush_queue(true).await;
        }
        assert_eq!(s.status().queued, 1);
        for i in 0..MAX_QUEUED as i64 {
            ctx.edit(
                &game(&format!("steam:{i}"), 1000 + i, json!({})),
                &format!("steam-{}", 1000 + i),
                local_players(2),
            )
            .await;
        }
        assert_eq!(s.status().queued, MAX_QUEUED as i64);
        assert!(ctx
            .notices()
            .iter()
            .any(|n| n.kind == MetadataCloudNoticeKind::Error && n.title == "Game 620"));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn stops_a_flush_at_the_first_429_and_waits_before_the_next() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        for g in ctx.library.games() {
            ctx.edit(&g, &format!("steam-{}", g.external_id), local_players(2))
                .await;
        }
        ctx.edit(&game("steam:5", 5, json!({})), "steam-5", local_players(3))
            .await;
        assert_eq!(s.status().queued, 3);
        let posts = Arc::new(AtomicUsize::new(0));
        let count = posts.clone();
        ctx.push(route(move |c| {
            if c.url != SUGGEST {
                return None;
            }
            count.fetch_add(1, Ordering::SeqCst);
            Some(
                res(
                    json!({ "ok": false, "error": "too many suggestions (client); try again later" }),
                    429,
                )
                .with_header("Retry-After", "120"),
            )
        }));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        s.flush_queue(false).await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        let status = s.status();
        assert_eq!(status.queued, 3);
        assert_eq!(status.queue_limit, Some(MetadataQueueLimit::Client));
        assert_eq!(
            status.queue_next_at,
            Some(iso(start_ms() + 120_000 + QUEUE_RATE_LIMIT_MARGIN_MS))
        );
        // backing off: the hourly flush and a save send nothing now
        s.flush_queue(false).await;
        ctx.edit(&ctx.library.at(0), "steam-620", local_players(4))
            .await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Queued);
        let wording = Regex::new(
            r"^Game 620: saved here\. 3 edits waiting to be suggested\. The suggestion service accepts 30 per hour from one PC; PlayOut sends the rest automatically \(next at .+\)\.$",
        )
        .unwrap();
        assert!(
            wording.is_match(&ctx.last_notice().message),
            "{}",
            ctx.last_notice().message
        );
        // a new relay (forced flush) tries again, still stopping at the first failure
        s.flush_queue(true).await;
        assert_eq!(posts.load(Ordering::SeqCst), 2);
        s.dispose().await;
        let queue = read_json(&ctx.file("queue.json"));
        let waiting = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == json!("steam-620"))
            .unwrap();
        assert!(waiting["lastError"]
            .as_str()
            .unwrap_or("")
            .contains("accepts 30 per hour from one PC"));
        assert!(!queue.to_string().contains("Waiting before sending again"));
        ctx.finish().await;
    }

    /// The TS test faked `setTimeout` only; here tokio's clock is paused and moved on by hand, with the service's
    /// own clock.
    #[tokio::test(start_paused = true)]
    async fn waits_exactly_the_relays_retry_after_every_hour_never_doubling_and_its_timer_sends_the_next_batch(
    ) {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        let mut games = ctx.library.games();
        games.push(game("steam:5", 5, json!({})));
        games.push(game("steam:6", 6, json!({})));
        for g in &games {
            ctx.edit(g, &format!("steam-{}", g.external_id), local_players(4))
                .await;
        }
        assert_eq!(s.status().queued, 4);
        // The relay takes one suggestion per "hour" here, then answers 429 until the hour is over.
        let allowance = Arc::new(AtomicI64::new(1));
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (left, keys) = (allowance.clone(), sent.clone());
        ctx.push(route(move |c| {
            if c.url != SUGGEST {
                return None;
            }
            if left.load(Ordering::SeqCst) <= 0 {
                return Some(
                    res(
                        json!({ "ok": false, "error": "too many suggestions (client); try again later" }),
                        429,
                    )
                    .with_header("Retry-After", "3600"),
                );
            }
            left.fetch_sub(1, Ordering::SeqCst);
            let mut keys = keys.lock();
            keys.push(c.body_text("key"));
            ok(
                json!({ "ok": true, "pr": { "number": keys.len(), "url": "https://github.com/x/pull/1" } }),
            )
        }));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        s.flush_queue(false).await;
        let wait = 3_600_000 + QUEUE_RATE_LIMIT_MARGIN_MS;
        assert_eq!(*sent.lock(), ["steam-620"]);
        let status = s.status();
        assert_eq!(status.queued, 3);
        assert_eq!(status.queue_limit, Some(MetadataQueueLimit::Client));
        assert_eq!(status.queue_next_at, Some(iso(start_ms() + wait)));
        for (i, key) in ["steam-400", "steam-5"].into_iter().enumerate() {
            // Nothing goes a moment early: the timer waits for the time it was set to.
            ctx.tick(wait - 1000);
            tokio::time::advance(Duration::from_millis((wait - 1000) as u64)).await;
            settle().await;
            assert_eq!(sent.lock().len(), i + 1);
            allowance.store(1, Ordering::SeqCst);
            ctx.tick(1000);
            tokio::time::advance(Duration::from_millis(1000)).await;
            settle().await;
            assert_eq!(sent.lock().last().map(String::as_str), Some(key));
            // Limited again at once: the same wait as before, not a doubled one.
            let status = s.status();
            assert_eq!(status.queued, 2 - i as i64);
            assert_eq!(status.queue_limit, Some(MetadataQueueLimit::Client));
            assert_eq!(status.queue_next_at, Some(iso(ctx.now() + wait)));
        }
        allowance.store(1, Ordering::SeqCst);
        ctx.tick(wait);
        tokio::time::advance(Duration::from_millis(wait as u64)).await;
        settle().await;
        assert_eq!(
            *sent.lock(),
            ["steam-620", "steam-400", "steam-5", "steam-6"]
        );
        let status = s.status();
        assert_eq!(status.queued, 0);
        assert_eq!(status.queue_limit, None);
        assert_eq!(status.queue_next_at, None);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn names_the_limit_each_relay_429_is_about_and_keeps_waiting_the_retry_after_for_each() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        ctx.edit(&ctx.library.at(0), "steam-620", local_players(4))
            .await;
        let error = Arc::new(Mutex::new(String::new()));
        let state = error.clone();
        ctx.push(route(move |c| {
            (c.url == SUGGEST).then(|| {
                res(json!({ "ok": false, "error": state.lock().clone() }), 429)
                    .with_header("Retry-After", "3600")
            })
        }));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        for (message, limit) in [
            (
                "too many suggestions wait for review; try again later",
                MetadataQueueLimit::Backlog,
            ),
            (
                "too many suggestions (ip48); try again later",
                MetadataQueueLimit::Network,
            ),
            (
                "too many suggestions (global); try again later",
                MetadataQueueLimit::Service,
            ),
        ] {
            *error.lock() = message.to_string();
            s.flush_queue(true).await;
            let status = s.status();
            assert_eq!(status.queued, 1);
            assert_eq!(status.queue_limit, Some(limit));
            assert_eq!(
                status.queue_next_at,
                Some(iso(ctx.now() + 3_600_000 + QUEUE_RATE_LIMIT_MARGIN_MS))
            );
        }
        ctx.finish().await;
    }

    #[tokio::test]
    async fn a_token_saved_while_a_flush_waits_on_the_relay_publishes_the_waiting_edits_at_once_not_after_its_429_wait(
    ) {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        let mut games = ctx.library.games();
        games.push(game("steam:5", 5, json!({})));
        for g in &games {
            ctx.edit(g, &format!("steam-{}", g.external_id), local_players(4))
                .await;
        }
        assert_eq!(s.status().queued, 3);
        let answer: Arc<Mutex<Option<oneshot::Sender<FetchResponse>>>> = Arc::new(Mutex::new(None));
        let posts = Arc::new(AtomicUsize::new(0));
        let (pending, count) = (answer.clone(), posts.clone());
        ctx.push(slow_route(move |c| {
            if c.url != SUGGEST {
                return futures::future::ready(None).boxed();
            }
            count.fetch_add(1, Ordering::SeqCst);
            let (resolve, answered) = oneshot::channel::<FetchResponse>();
            *pending.lock() = Some(resolve);
            async move { answered.await.ok() }.boxed()
        }));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        // The owner saves the token while the relay has not answered yet.
        assert_eq!(
            s.set_config(token_patch(TOKEN)).await.unwrap().token.state,
            MetadataTokenState::Ok
        );
        let resolve = answer.lock().take().expect("the relay was asked");
        let _ = resolve.send(
            res(
                json!({ "ok": false, "error": "too many suggestions (client); try again later" }),
                429,
            )
            .with_header("Retry-After", "3570"),
        );
        settle().await;
        settle().await;
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        let mut written: Vec<String> = files.lock().keys().cloned().collect();
        written.sort();
        assert_eq!(
            written,
            [
                "games/steam-400.json",
                "games/steam-5.json",
                "games/steam-620.json"
            ]
        );
        let status = s.status();
        assert_eq!(status.queued, 0);
        assert_eq!(status.queue_limit, None);
        assert_eq!(status.queue_next_at, None);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn doubles_the_wait_on_real_failures_a_flush_that_sends_something_starts_it_afresh() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        let mut games = ctx.library.games();
        games.push(game("steam:5", 5, json!({})));
        for g in &games {
            ctx.edit(g, &format!("steam-{}", g.external_id), local_players(2))
                .await;
        }
        let accept = Arc::new(AtomicI64::new(0));
        let left = accept.clone();
        ctx.push(route(move |c| {
            if c.url != SUGGEST {
                return None;
            }
            if left.load(Ordering::SeqCst) <= 0 {
                return Some(res(json!({ "ok": false, "error": "upstream" }), 503));
            }
            left.fetch_sub(1, Ordering::SeqCst);
            ok(json!({ "ok": true, "pr": { "number": 1, "url": "https://github.com/x/pull/1" } }))
        }));
        s.set_config(relay_patch("https://relay.test"))
            .await
            .unwrap();
        settle().await;
        s.flush_queue(false).await;
        let status = s.status();
        assert_eq!(status.queue_limit, None);
        assert_eq!(status.queue_next_at, Some(iso(ctx.now() + QUEUE_RETRY_MS)));
        ctx.tick(QUEUE_RETRY_MS);
        s.flush_queue(false).await;
        assert_eq!(
            s.status().queue_next_at,
            Some(iso(ctx.now() + 2 * QUEUE_RETRY_MS))
        );
        ctx.tick(2 * QUEUE_RETRY_MS);
        accept.store(1, Ordering::SeqCst);
        s.flush_queue(false).await;
        let status = s.status();
        assert_eq!(status.queued, 2);
        assert_eq!(status.queue_next_at, Some(iso(ctx.now() + QUEUE_RETRY_MS)));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn takes_a_reset_field_out_of_the_waiting_edit() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"], "localPlayers": 2 })),
        )
        .await;
        ctx.edit(
            &ctx.library.at(1),
            "steam-400",
            set(json!({ "genres": ["A"] })),
        )
        .await;
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            cleared(&[MetadataEditField::Genres]),
        )
        .await;
        // set_metadata_edit with a field it removes, and a new value
        ctx.edit(
            &ctx.library.at(1),
            "steam-400",
            MetadataEditChange {
                cleared: Some(vec![MetadataEditField::Genres]),
                ..local_players(1)
            },
        )
        .await;
        s.dispose().await;
        let queue = read_json(&ctx.file("queue.json"));
        let items: Vec<Value> = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i["key"], i["fields"]]))
            .collect();
        assert_eq!(
            Value::Array(items),
            json!([
                ["steam-620", { "localPlayers": 2 }],
                ["steam-400", { "localPlayers": 1 }]
            ])
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn drops_the_whole_waiting_edit_when_every_field_is_reset() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["Puzzle"] })),
        )
        .await;
        assert_eq!(s.status().queued, 1);
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            MetadataEditChange {
                set: None,
                cleared: None,
            },
        )
        .await;
        assert_eq!(s.status().queued, 0);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn sends_nothing_when_suggesting_is_turned_off() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({}),
            json!({ "relayUrl": "https://relay.test" }),
            "\"v1\"",
        ));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        s.set_config(suggest_patch(false)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["A"] })),
        )
        .await;
        assert!(!ctx
            .calls()
            .iter()
            .any(|c| c.url.starts_with("https://relay.test")));
        assert_eq!(s.status().queued, 0);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_an_edit_with_html_on_this_pc_instead_of_sending_it() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({}),
            json!({ "relayUrl": "https://relay.test" }),
            "\"v1\"",
        ));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "description": "Fun <script>x</script>", "genres": ["A"] })),
        )
        .await;
        assert!(!ctx
            .calls()
            .iter()
            .any(|c| c.url.starts_with("https://relay.test")));
        assert_eq!(s.status().queued, 0);
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Error);
        assert!(ctx.last_notice().message.contains("Description"));
        ctx.finish().await;
    }
}

mod owner_suggestions {
    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;

    fn log() -> Log {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn logged(log: &Log) -> Vec<String> {
        log.lock().clone()
    }

    fn pull_routes(files: &Files, log: &Log) -> Route {
        let head = json!({
            "key": "steam-620",
            "title": "Portal 2",
            "fields": { "genres": ["Puzzle"], "hltb": { "main": 9 } }
        })
        .to_string();
        let pull7 = json!({
            "number": 7,
            "html_url": "https://github.com/pr/7",
            "title": "Suggestion: Portal 2",
            "created_at": "2026-11-15T00:00:00Z",
            "labels": [{ "name": "suggestion" }],
            "head": {
                "sha": "h7",
                "ref": "suggest/steam-620-ab",
                "repo": { "full_name": "jeremybris/PlayOut-metadata" }
            }
        });
        let (files, log) = (files.clone(), log.clone());
        let counter = AtomicUsize::new(0);
        route(move |c| {
            let path = c.url.get(API.len()..).unwrap_or("");
            if path.starts_with("/pulls?state=open") {
                return ok(json!([
                    pull7,
                    {
                        "number": 8,
                        "html_url": "https://github.com/pr/8",
                        "title": "Docs",
                        "created_at": "2026-11-15T00:00:00Z",
                        "labels": [],
                        "head": { "sha": "h8", "ref": "docs", "repo": { "full_name": "jeremybris/PlayOut-metadata" } }
                    }
                ]));
            }
            if path == "/pulls/7/files?per_page=100" {
                return ok(json!([{ "filename": "games/steam-620.json" }]));
            }
            if path == "/pulls/7" && c.method == "GET" {
                return ok(pull7.clone());
            }
            if path == "/contents/games/steam-620.json?ref=h7" {
                return ok(
                    json!({ "content": to_base64(&head), "encoding": "base64", "sha": "s" }),
                );
            }
            if path == "/pulls/7/merge" && c.method == "PUT" {
                log.lock().push(format!("merge {}", c.body_text("sha")));
                return ok(json!({ "merged": true }));
            }
            if path == "/pulls/7" && c.method == "PATCH" {
                log.lock().push(format!("close {}", c.body_text("state")));
                return ok(json!({}));
            }
            if c.method == "DELETE" {
                log.lock().push(format!("delete {path}"));
                return Some(FetchResponse::empty(204));
            }
            repo_answer(&files, &counter, c)
        })
    }

    #[tokio::test]
    async fn lists_the_open_suggestions_with_each_field_old_to_new() {
        let ctx = Ctx::new();
        let files = files(&[(
            "games/steam-620.json",
            json!({ "fields": { "genres": ["Action"] } }),
            "m",
        )]);
        let log = log();
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(pull_routes(&files, &log));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        let list = s.suggestions().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].number, 7);
        assert_eq!(list[0].key.as_deref(), Some("steam-620"));
        assert_eq!(list[0].game_title, "Portal 2");
        assert_eq!(
            j(&list[0].changes),
            json!([
                { "field": "genres", "label": "Genres", "before": "Action", "after": "Puzzle" },
                { "field": "hltb", "label": "How long to beat", "before": "(not set)", "after": "Main 9 h" }
            ])
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn approves_merges_the_reviewed_head_and_shows_it_and_rejects_closes_deletes_the_branch()
    {
        let ctx = Ctx::new();
        let files = files(&[]);
        let log = log();
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(pull_routes(&files, &log));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        s.resolve_suggestion(7, MetadataSuggestionAction::Approve, Some("h7"))
            .await
            .unwrap();
        assert_eq!(logged(&log), ["merge h7"]);
        assert_eq!(
            ctx.cloud("steam-620"),
            json!({ "genres": ["Puzzle"], "hltb": { "main": 9 } })
        );
        s.resolve_suggestion(7, MetadataSuggestionAction::Reject, None)
            .await
            .unwrap();
        assert_eq!(
            logged(&log),
            [
                "merge h7",
                "close closed",
                "delete /git/refs/heads/suggest/steam-620-ab"
            ]
        );
        ctx.finish().await;
    }

    /// What GitHub answers about PR #9.
    struct Pr9 {
        heads: Vec<String>,
        changed: Vec<String>,
        head_file: Value,
        merge: u16,
        in_repo: bool,
        /// The file at the base b9 (default: genres Action).
        base_file: Option<Value>,
        /// The last comment posted.
        comment: Option<String>,
        reads: usize,
    }

    type Pr9State = Arc<Mutex<Pr9>>;

    fn pr9_state(heads: &[&str], changed: &[&str], head_file: Value, merge: u16) -> Pr9State {
        Arc::new(Mutex::new(Pr9 {
            heads: heads.iter().map(|h| h.to_string()).collect(),
            changed: changed.iter().map(|c| c.to_string()).collect(),
            head_file,
            merge,
            in_repo: true,
            base_file: None,
            comment: None,
            reads: 0,
        }))
    }

    fn pull9(sha: &str, in_repo: bool) -> Value {
        json!({
            "number": 9,
            "html_url": "https://github.com/pr/9",
            "title": "Suggestion: Portal 2",
            "created_at": "2026-11-15T00:00:00Z",
            "labels": [{ "name": "suggestion" }],
            "head": {
                "sha": sha,
                "ref": "suggest/steam-620-cd",
                "repo": {
                    "full_name": if in_repo { "jeremybris/PlayOut-metadata" } else { "someone/fork" }
                }
            },
            "base": { "sha": "b9" }
        })
    }

    /// PR #9 for steam-620: head h9 on base b9; `state` changes what GitHub answers.
    fn pr9(files: &Files, log: &Log, state: &Pr9State) -> Route {
        static REF: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new(r"\?ref=(.+)$").expect("static regex"));
        let (files, log, state) = (files.clone(), log.clone(), state.clone());
        let counter = AtomicUsize::new(0);
        route(move |c| {
            let path = c.url.get(API.len()..).unwrap_or("");
            let mut state = state.lock();
            if path.starts_with("/pulls?state=open") {
                return ok(json!([pull9(&state.heads[0], state.in_repo)]));
            }
            if path == "/pulls/9" && c.method == "GET" {
                let index = state.reads.min(state.heads.len() - 1);
                state.reads += 1;
                return ok(pull9(&state.heads[index], state.in_repo));
            }
            if path == "/pulls/9/files?per_page=100" {
                let changed: Vec<Value> = state
                    .changed
                    .iter()
                    .map(|filename| json!({ "filename": filename }))
                    .collect();
                return ok(Value::Array(changed));
            }
            let reference = REF.captures(path).map(|found| found[1].to_string());
            if let Some(reference) = reference.filter(|reference| reference != "main") {
                let text = if reference == "b9" {
                    state
                        .base_file
                        .clone()
                        .unwrap_or_else(|| portal(json!({ "genres": ["Action"] })))
                        .to_string()
                } else {
                    state.head_file.to_string()
                };
                return ok(json!({
                    "content": to_base64(&text),
                    "encoding": "base64",
                    "sha": format!("blob-{reference}")
                }));
            }
            if path == "/pulls/9/merge" && c.method == "PUT" {
                log.lock().push(format!("merge {}", c.body_text("sha")));
                return Some(if state.merge == 200 {
                    res(json!({ "merged": true }), 200)
                } else {
                    res(
                        json!({ "message": "Pull Request is not mergeable" }),
                        state.merge,
                    )
                });
            }
            if path == "/issues/9/comments" && c.method == "POST" {
                log.lock().push("comment".to_string());
                state.comment = Some(c.body_text("body"));
                return Some(res(json!({}), 201));
            }
            if path == "/pulls/9" && c.method == "PATCH" {
                log.lock().push(format!("close {}", c.body_text("state")));
                return ok(json!({}));
            }
            if c.method == "DELETE" {
                log.lock().push(format!("delete {path}"));
                return Some(FetchResponse::empty(204));
            }
            if path.starts_with("/contents/") && c.method == "PUT" {
                log.lock().push(format!("put {path}"));
            }
            repo_answer(&files, &counter, c)
        })
    }

    fn portal(fields: Value) -> Value {
        json!({ "key": "steam-620", "title": "Portal 2", "fields": fields })
    }

    async fn owner(ctx: &Ctx, route: Route) -> Arc<MetadataCloudService> {
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(route);
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        s
    }

    /// The message `resolve_suggestion(9, approve, reviewed)` is refused with.
    async fn refused(s: &MetadataCloudService, reviewed: Option<&str>) -> String {
        s.resolve_suggestion(9, MetadataSuggestionAction::Approve, reviewed)
            .await
            .expect_err("refused")
            .to_string()
    }

    #[tokio::test]
    async fn approve_refuses_a_head_that_moved_since_it_was_reviewed_or_while_it_was_checked() {
        let ctx = Ctx::new();
        let log = log();
        let files = files(&[]);
        let state = pr9_state(
            &["h9", "h9", "h9x"],
            &["games/steam-620.json"],
            portal(json!({ "genres": ["Puzzle"] })),
            200,
        );
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        // approving needs the head the owner reviewed
        assert!(refused(&s, None).await.contains("as it was reviewed"));
        assert!(refused(&s, Some("h0")).await.contains("changed after"));
        assert!(refused(&s, Some("h9")).await.contains("changed after"));
        assert_eq!(logged(&log), Vec::<String>::new());
        ctx.finish().await;
    }

    #[tokio::test]
    async fn lists_what_approving_would_change_head_against_its_base_from_main_as_it_is_now() {
        let ctx = Ctx::new();
        let log = log();
        // main moved on since the suggestion was opened: description D2, tags Y, hltb 8
        let files = files(&[(
            "games/steam-620.json",
            portal(
                json!({ "genres": ["Action"], "description": "D2", "tags": ["Y"], "hltb": { "main": 8 } }),
            ),
            "m1",
        )]);
        // description as at its base (not a change), hltb as main has it, tags removed, genres changed
        let state = pr9_state(
            &["h9"],
            &["games/steam-620.json"],
            portal(json!({ "genres": ["Puzzle"], "description": "D1", "hltb": { "main": 8 } })),
            200,
        );
        state.lock().base_file = Some(portal(
            json!({ "genres": ["Action"], "description": "D1", "tags": ["X"] }),
        ));
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        let list = s.suggestions().await.unwrap();
        let item = &list[0];
        assert_eq!(item.number, 9);
        assert_eq!(item.key.as_deref(), Some("steam-620"));
        assert_eq!(item.head_sha, "h9");
        assert_eq!(
            j(&item.changes),
            json!([
                { "field": "genres", "label": "Genres", "before": "Action", "after": "Puzzle" },
                { "field": "tags", "label": "Tags", "before": "Y", "after": "(not set)" }
            ])
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn approve_applies_a_field_the_suggestion_removes_when_it_no_longer_merges() {
        let ctx = Ctx::new();
        let log = log();
        let files = files(&[(
            "games/steam-620.json",
            portal(json!({ "genres": ["Action"], "tags": ["X"], "hltb": { "main": 8 } })),
            "m1",
        )]);
        let state = pr9_state(
            &["h9"],
            &["games/steam-620.json"],
            portal(json!({ "genres": ["Action"] })),
            405,
        );
        state.lock().base_file = Some(portal(json!({ "genres": ["Action"], "tags": ["X"] })));
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        s.resolve_suggestion(9, MetadataSuggestionAction::Approve, Some("h9"))
            .await
            .unwrap();
        assert_eq!(
            logged(&log),
            [
                "merge h9",
                "put /contents/games/steam-620.json",
                "comment",
                "close closed",
                "delete /git/refs/heads/suggest/steam-620-cd"
            ]
        );
        let written = file_json(&files, "games/steam-620.json");
        assert_eq!(
            written["fields"],
            json!({ "genres": ["Action"], "hltb": { "main": 8 } })
        );
        assert_eq!(ctx.cloud("steam-620"), written["fields"]);
        assert!(state
            .lock()
            .comment
            .clone()
            .unwrap_or_default()
            .contains("were applied"));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn approve_reports_nothing_applied_when_main_already_has_what_the_suggestion_changes() {
        let ctx = Ctx::new();
        let log = log();
        let files = files(&[(
            "games/steam-620.json",
            portal(json!({ "genres": ["Puzzle"] })),
            "m1",
        )]);
        let state = pr9_state(
            &["h9"],
            &["games/steam-620.json"],
            portal(json!({ "genres": ["Puzzle"] })),
            409,
        );
        state.lock().base_file = Some(portal(json!({ "genres": ["Action"], "tags": ["X"] })));
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        s.resolve_suggestion(9, MetadataSuggestionAction::Approve, Some("h9"))
            .await
            .unwrap();
        assert!(!logged(&log).contains(&"put /contents/games/steam-620.json".to_string()));
        assert!(state
            .lock()
            .comment
            .clone()
            .unwrap_or_default()
            .contains("already has"));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn approve_refuses_other_files_an_invalid_file_and_html_and_merges_the_checked_head() {
        let ctx = Ctx::new();
        let log = log();
        let files = files(&[]);
        let state = pr9_state(
            &["h9"],
            &["games/steam-620.json", "config.json"],
            portal(json!({ "genres": ["Puzzle"] })),
            200,
        );
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        assert!(refused(&s, Some("h9")).await.contains("other files"));
        state.lock().changed = vec!["games/steam-620.json".to_string()];
        state.lock().head_file =
            json!({ "key": "steam-620", "fields": { "localPlayers": "four" } });
        assert!(refused(&s, Some("h9")).await.contains("not valid"));
        state.lock().head_file = json!({ "key": "steam-440", "fields": { "localPlayers": 4 } });
        assert!(refused(&s, Some("h9")).await.contains("not valid"));
        state.lock().head_file = portal(json!({ "description": "<img src=x onerror=alert(1)>" }));
        assert!(refused(&s, Some("h9")).await.contains("does not accept"));
        assert_eq!(logged(&log), Vec::<String>::new());
        state.lock().head_file = portal(json!({ "genres": ["Puzzle"] }));
        s.resolve_suggestion(9, MetadataSuggestionAction::Approve, Some("h9"))
            .await
            .unwrap();
        assert_eq!(logged(&log), ["merge h9"]);
        assert_eq!(ctx.cloud("steam-620"), json!({ "genres": ["Puzzle"] }));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn approve_applies_a_suggestion_that_no_longer_merges_onto_the_current_file_then_closes_it(
    ) {
        let ctx = Ctx::new();
        let log = log();
        // main moved on since the suggestion was opened (an owner publish of the same game)
        let files = files(&[(
            "games/steam-620.json",
            portal(json!({ "genres": ["Action"], "hltb": { "main": 8 } })),
            "m1",
        )]);
        let state = pr9_state(
            &["h9"],
            &["games/steam-620.json"],
            portal(json!({ "genres": ["Puzzle"] })),
            405,
        );
        let s = owner(&ctx, pr9(&files, &log, &state)).await;
        s.resolve_suggestion(9, MetadataSuggestionAction::Approve, Some("h9"))
            .await
            .unwrap();
        assert_eq!(
            logged(&log),
            [
                "merge h9",
                "put /contents/games/steam-620.json",
                "comment",
                "close closed",
                "delete /git/refs/heads/suggest/steam-620-cd"
            ]
        );
        let written = file_json(&files, "games/steam-620.json");
        assert_eq!(
            written["fields"],
            json!({ "genres": ["Puzzle"], "hltb": { "main": 8 } })
        );
        assert_eq!(ctx.cloud("steam-620"), written["fields"]);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn refuses_without_a_working_token() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({})));
        let s = ctx.create();
        s.start().await.unwrap();
        assert!(s
            .suggestions()
            .await
            .expect_err("refused")
            .to_string()
            .contains("token"));
        assert!(s
            .resolve_suggestion(7, MetadataSuggestionAction::Approve, Some("h7"))
            .await
            .expect_err("refused")
            .to_string()
            .contains("token"));
        ctx.finish().await;
    }
}

mod queue_saves_while_an_edit_is_being_sent {
    use super::*;

    #[tokio::test]
    async fn a_field_reset_while_its_save_is_being_sent_is_not_queued_again() {
        let ctx = Ctx::new();
        let (wait, open) = gate();
        ctx.push(all_json(
            json!({}),
            json!({ "relayUrl": "https://relay.test" }),
            "\"v1\"",
        ));
        ctx.push(slow_route(move |c| {
            if c.url != "https://relay.test/suggest" {
                return futures::future::ready(None).boxed();
            }
            let wait = wait.clone();
            async move {
                wait.await;
                Some(res(json!({ "ok": false, "error": "busy" }), 503))
            }
            .boxed()
        }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        let saving = ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["A"], "localPlayers": 2 })),
        );
        settle().await;
        assert!(ctx
            .calls()
            .iter()
            .any(|c| c.url == "https://relay.test/suggest"));
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            cleared(&[MetadataEditField::Genres]),
        )
        .await;
        let _ = open.send(());
        saving.await;
        assert_eq!(ctx.last_notice().kind, MetadataCloudNoticeKind::Queued);
        s.dispose().await;
        let queue = read_json(&ctx.file("queue.json"));
        let items: Vec<Value> = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i["key"], i["fields"], i["attempts"]]))
            .collect();
        assert_eq!(
            Value::Array(items),
            json!([["steam-620", { "localPlayers": 2 }, 1]])
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn a_newer_save_replaces_the_waiting_value_so_the_older_one_is_never_sent_after_it() {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        // GitHub cannot be reached: A waits
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["A"] })),
        )
        .await;
        assert_eq!(s.status().queued, 1);
        ctx.push(repo(&files));
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["B"] })),
        )
        .await;
        assert_eq!(s.status().queued, 0);
        s.flush_queue(true).await;
        assert_eq!(ctx.puts().len(), 1);
        assert_eq!(
            file_json(&files, "games/steam-620.json")["fields"],
            json!({ "genres": ["B"] })
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn a_save_made_while_a_flush_sends_the_older_value_goes_after_it_and_the_newer_value_wins(
    ) {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["A"] })),
        )
        .await;
        assert_eq!(s.status().queued, 1);
        let (wait, open) = gate();
        let held = Arc::new(AtomicBool::new(false));
        let holding = held.clone();
        ctx.push(slow_route(move |c| {
            if c.method == "PUT" && !holding.swap(true, Ordering::SeqCst) {
                let wait = wait.clone();
                return async move {
                    wait.await;
                    None
                }
                .boxed();
            }
            futures::future::ready(None).boxed()
        }));
        ctx.push(repo(&files));
        let flushing = s.flush_queue(true);
        settle().await;
        assert!(held.load(Ordering::SeqCst));
        let saving = ctx.edit(
            &ctx.library.at(0),
            "steam-620",
            set(json!({ "genres": ["B"] })),
        );
        settle().await;
        // nothing else goes while the flush's write is under way
        assert_eq!(ctx.puts().len(), 1);
        let _ = open.send(());
        futures::join!(flushing, saving);
        let sent: Vec<Value> = ctx
            .puts()
            .iter()
            .map(|c| {
                let file: Value =
                    serde_json::from_str(&from_base64(&c.body_text("content"))).expect("JSON");
                file["fields"].clone()
            })
            .collect();
        assert_eq!(
            Value::Array(sent),
            json!([{ "genres": ["A"] }, { "genres": ["B"] }])
        );
        assert_eq!(
            file_json(&files, "games/steam-620.json")["fields"],
            json!({ "genres": ["B"] })
        );
        assert_eq!(s.status().queued, 0);
        ctx.finish().await;
    }
}

mod recompilations_added_in_the_browser {
    use super::*;

    const RELAY: &str = "https://relay.test";

    fn zelda() -> SubmitRecompOptions {
        SubmitRecompOptions {
            id: "github:zeldaret/mm".to_string(),
            repo: "ZeldaRET/mm".to_string(),
            game: "Majora's Mask".to_string(),
            system_id: "n64".to_string(),
            blurb: Some("A PC port.".to_string()),
        }
    }

    /// The same recompilation of the repository a/b.
    fn other() -> SubmitRecompOptions {
        SubmitRecompOptions {
            id: "github:a/b".to_string(),
            repo: "a/b".to_string(),
            ..zelda()
        }
    }

    /// `base` with `patch`'s keys.
    fn patched(mut base: Value, patch: Value) -> Value {
        if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
            for (key, value) in patch {
                base.insert(key.clone(), value.clone());
            }
        }
        base
    }

    fn row(patch: Value) -> Value {
        patched(
            json!({
                "id": "github:zeldaret/mm",
                "repo": "ZeldaRET/mm",
                "repoUrl": "https://github.com/ZeldaRET/mm",
                "game": "Majora's Mask",
                "systemId": "n64",
                "blurb": "A PC port.",
                "addedAt": "2026-11-20T00:00:00.000Z"
            }),
            patch,
        )
    }

    fn with_relay() -> Route {
        all_json(json!({}), json!({ "relayUrl": RELAY }), "\"v1\"")
    }

    /// The relay's /suggest-recomp answering with `status` (the bodies sent go in `sent`).
    fn relay(status: u16, body: Value, sent: &Arc<Mutex<Vec<Value>>>) -> Route {
        let sent = sent.clone();
        route(move |c| {
            if c.url != format!("{RELAY}/suggest-recomp") || c.method != "POST" {
                return None;
            }
            sent.lock().push(c.body.clone().unwrap_or(Value::Null));
            Some(res(body.clone(), status))
        })
    }

    fn sent_list() -> Arc<Mutex<Vec<Value>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn state(state: AddedRecompState) -> RecompSendResult {
        RecompSendResult {
            state: Some(state),
            pr_url: None,
            refused: None,
        }
    }

    #[tokio::test]
    async fn reads_all_json_recomps_strictly_and_tells_the_listeners_when_the_list_changes() {
        let ctx = Ctx::new();
        ctx.push(all_json(
            json!({}),
            json!({
                "recomps": [
                    row(json!({})),
                    row(json!({})), // twice: kept once
                    row(json!({ "id": "github:other/mm" })), // the id is not the repository's
                    row(json!({ "id": "github:a/b", "repo": "a/b", "repoUrl": "https://evil.example/a/b" })),
                    row(json!({ "id": "github:a/c", "repo": "a/c", "repoUrl": "https://github.com/a/c", "systemId": "nope" })),
                    row(json!({ "id": "github:a/d", "repo": "a/d", "repoUrl": "https://github.com/a/d", "game": "<b>x</b>" })),
                    row(json!({ "id": "github:a/e", "repo": "a/e", "repoUrl": "https://github.com/a/e", "game": "" })),
                    row(json!({ "id": "github:a/..", "repo": "a/..", "repoUrl": "https://github.com/a/.." })),
                    "junk"
                ]
            }),
            "\"v1\"",
        ));
        let s = ctx.create();
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        let _off = s.on_cloud_recomps(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        s.start().await.unwrap();
        s.sync().await;
        assert_eq!(
            j(&s.cloud_recomps()),
            json!([{
                "id": "github:zeldaret/mm",
                "repo": "ZeldaRET/mm",
                "repoUrl": "https://github.com/ZeldaRET/mm",
                "game": "Majora's Mask",
                "systemId": "n64",
                "blurb": "A PC port.",
                "addedAt": "2026-11-20T00:00:00.000Z"
            }])
        );
        assert_eq!(told.load(Ordering::SeqCst), 1);
        s.sync().await; // 304: nothing changed
        assert_eq!(told.load(Ordering::SeqCst), 1);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn does_not_send_the_etag_of_a_cache_an_older_playout_wrote_no_recomps_then_caches_them()
    {
        let ctx = Ctx::new();
        ctx.write(
            "cache.json",
            &json!({ "version": 1, "etag": "\"v1\"", "games": { "steam-620": { "genres": ["Old"] } } }),
        );
        ctx.push(all_json(
            json!({ "steam-620": { "genres": ["Old"] } }),
            json!({ "recomps": [row(json!({}))] }),
            "\"v1\"",
        ));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        let first = ctx.calls_to(ALL_URL);
        assert_eq!(first[0].header("If-None-Match"), None);
        let ids: Vec<String> = s.cloud_recomps().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["github:zeldaret/mm"]);
        s.sync().await;
        assert_eq!(
            ctx.calls_to(ALL_URL)
                .last()
                .unwrap()
                .header("If-None-Match"),
            Some("\"v1\"")
        );
        s.dispose().await;
        let cache = read_json(&ctx.file("cache.json"));
        assert_eq!(cache["recomps"].as_array().map(Vec::len), Some(1));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn caches_an_empty_list_when_all_json_has_no_recomps_one_built_before_them() {
        let ctx = Ctx::new();
        ctx.push(all_games(json!({ "steam-620": { "genres": ["A"] } })));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        s.dispose().await;
        let cache = read_json(&ctx.file("cache.json"));
        assert_eq!(cache["recomps"], json!([]));
        ctx.finish().await;
    }

    #[tokio::test]
    async fn suggests_through_the_relay_with_the_link_the_game_and_the_console() {
        let ctx = Ctx::new();
        let sent = sent_list();
        ctx.push(with_relay());
        ctx.push(relay(
            200,
            json!({
                "ok": true,
                "pr": { "number": 3, "url": "https://github.com/jeremybris/PlayOut-metadata/pull/3" }
            }),
            &sent,
        ));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        let result = s.submit_recomp(zelda()).await;
        assert_eq!(
            result,
            RecompSendResult {
                state: Some(AddedRecompState::Suggested),
                pr_url: Some("https://github.com/jeremybris/PlayOut-metadata/pull/3".to_string()),
                refused: None,
            }
        );
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 1);
        // `clientId: expect.any(String)`
        assert!(sent[0]["clientId"].is_string());
        assert_eq!(
            sent[0],
            json!({
                "url": "https://github.com/ZeldaRET/mm",
                "game": "Majora's Mask",
                "systemId": "n64",
                "blurb": "A PC port.",
                "appVersion": "0.1.138",
                "clientId": sent[0]["clientId"]
            })
        );
        assert_eq!(s.queued_recomp_ids(), Vec::<String>::new());
        ctx.finish().await;
    }

    #[tokio::test]
    async fn maps_the_relay_answers_409_listed_400_413_refused_404_5xx_429_wait_in_the_queue() {
        let answers = [
            (409, AddedRecompState::Published),
            (400, AddedRecompState::Local),
            (413, AddedRecompState::Local),
            (404, AddedRecompState::Queued),
            (503, AddedRecompState::Queued),
            (429, AddedRecompState::Queued),
        ];
        for (status, expected) in answers {
            // A new folder and a new service for each answer.
            let ctx = Ctx::new();
            ctx.push(with_relay());
            ctx.push(relay(
                status,
                json!({ "ok": false, "error": "x" }),
                &sent_list(),
            ));
            let s = ctx.create();
            s.start().await.unwrap();
            s.sync().await;
            let result = s.submit_recomp(zelda()).await;
            assert_eq!(result.state, Some(expected), "{status}");
            let waiting: Vec<String> = if expected == AddedRecompState::Queued {
                vec![zelda().id]
            } else {
                Vec::new()
            };
            assert_eq!(s.queued_recomp_ids(), waiting, "{status}");
            ctx.finish().await;
        }
    }

    #[tokio::test]
    async fn sends_nothing_while_suggest_my_edits_is_off_and_this_pc_is_not_the_owner() {
        let ctx = Ctx::new();
        let sent = sent_list();
        ctx.push(with_relay());
        ctx.push(relay(200, json!({ "ok": true }), &sent));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        s.set_config(suggest_patch(false)).await.unwrap();
        assert!(!s.sends_recomps());
        assert_eq!(
            s.submit_recomp(zelda()).await,
            state(AddedRecompState::Local)
        );
        assert_eq!(*sent.lock(), Vec::<Value>::new());
        ctx.finish().await;
    }

    #[tokio::test]
    async fn a_waiting_recompilation_goes_with_the_next_flush_and_tells_the_listeners_a_withdrawn_one_never_goes(
    ) {
        let ctx = Ctx::new();
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let up = Arc::new(AtomicBool::new(false));
        let (urls, answering) = (sent.clone(), up.clone());
        ctx.push(with_relay());
        ctx.push(route(move |c| {
            if c.url != format!("{RELAY}/suggest-recomp") {
                return None;
            }
            urls.lock().push(c.body_text("url"));
            Some(if answering.load(Ordering::SeqCst) {
                res(
                    json!({ "ok": true, "pr": { "url": "https://github.com/x/y/pull/9" } }),
                    200,
                )
            } else {
                res(json!({}), 502)
            })
        }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        let told: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        let _off = s.on_recomp_delivered(move |id, state, pr_url, _refused| {
            heard
                .lock()
                .push(json!({ "id": id, "state": state, "prUrl": pr_url }));
        });
        assert_eq!(
            s.submit_recomp(zelda()).await.state,
            Some(AddedRecompState::Queued)
        );
        assert_eq!(
            s.submit_recomp(other()).await.state,
            Some(AddedRecompState::Queued)
        );
        s.withdraw_recomp("github:a/b");
        up.store(true, Ordering::SeqCst);
        s.flush_queue(true).await;
        assert_eq!(
            Value::Array(told.lock().clone()),
            json!([{
                "id": "github:zeldaret/mm",
                "state": "suggested",
                "prUrl": "https://github.com/x/y/pull/9"
            }])
        );
        assert_eq!(s.queued_recomp_ids(), Vec::<String>::new());
        // Sent once when it was added (and failed); the flush after Remove leaves it out.
        assert_eq!(
            sent.lock()
                .iter()
                .filter(|url| url.ends_with("/a/b"))
                .count(),
            1
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn the_owner_publishes_recomps_owner_repo_json_and_shows_it_until_all_json_carries_it() {
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        let _off = s.on_cloud_recomps(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(
            s.submit_recomp(zelda()).await,
            state(AddedRecompState::Published)
        );
        let written = file_json(&files, "recomps/zeldaret__mm.json");
        assert_eq!(
            written,
            json!({
                "id": "github:zeldaret/mm",
                "repo": "ZeldaRET/mm",
                "repoUrl": "https://github.com/ZeldaRET/mm",
                "game": "Majora's Mask",
                "systemId": "n64",
                "blurb": "A PC port.",
                "addedAt": iso(start_ms()),
                "updatedAt": iso(start_ms())
            })
        );
        assert_eq!(told.load(Ordering::SeqCst), 1);
        let ids: Vec<String> = s.cloud_recomps().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["github:zeldaret/mm"]);
        // all.json carries it now: no longer pending.
        ctx.unshift(all_json(
            json!({}),
            json!({ "recomps": [row(json!({}))] }),
            "\"v2\"",
        ));
        s.sync().await;
        assert_eq!(s.cloud_recomps().len(), 1);
        s.dispose().await;
        let cache = read_json(&ctx.file("cache.json"));
        assert!(cache.get("pendingRecomps").is_none());
        // Publishing the same repository again finds its file: listed already, nothing written.
        let again = ctx.create();
        again.start().await.unwrap();
        again.set_config(token_patch(TOKEN)).await.unwrap();
        assert_eq!(
            again.submit_recomp(zelda()).await,
            state(AddedRecompState::Published)
        );
        assert_eq!(files.lock().len(), 1);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn never_writes_or_sends_a_recompilation_whose_text_the_repository_check_refuses() {
        // The owner: nothing is written on main.
        let ctx = Ctx::new();
        let files = files(&[]);
        ctx.push(all_games(json!({})));
        ctx.push(token_ok());
        ctx.push(repo(&files));
        let s = ctx.create();
        s.start().await.unwrap();
        s.set_config(token_patch(TOKEN)).await.unwrap();
        for game in [
            "<b>Majora</b>",
            "javascript:alert(1)",
            "Zel\tda",
            "Zel\u{0001}da",
        ] {
            let result = s
                .submit_recomp(SubmitRecompOptions {
                    game: game.to_string(),
                    ..zelda()
                })
                .await;
            assert_eq!(result.state, Some(AddedRecompState::Local), "{game}");
            assert!(
                result.refused.is_some_and(|refused| !refused.is_empty()),
                "{game}"
            );
        }
        assert_eq!(files.lock().len(), 0);
        assert_eq!(s.queued_recomp_ids(), Vec::<String>::new());
        ctx.finish().await;

        // Anyone else: nothing reaches the relay (a new folder, as after the TS `rm`).
        let ctx = Ctx::new();
        let sent = sent_list();
        ctx.push(with_relay());
        ctx.push(relay(200, json!({ "ok": true }), &sent));
        let other = ctx.create();
        other.start().await.unwrap();
        other.sync().await;
        assert_eq!(
            other
                .submit_recomp(SubmitRecompOptions {
                    game: "<img src=x onerror=alert(1)>".to_string(),
                    ..zelda()
                })
                .await
                .state,
            Some(AddedRecompState::Local)
        );
        assert_eq!(*sent.lock(), Vec::<Value>::new());
        ctx.finish().await;
    }

    #[tokio::test]
    async fn answers_state_null_nothing_to_note_when_a_running_flush_sent_the_add_first() {
        let ctx = Ctx::new();
        let up = Arc::new(AtomicBool::new(false));
        let answering = up.clone();
        ctx.push(with_relay());
        ctx.push(route(move |c| {
            if c.url != format!("{RELAY}/suggest-recomp") {
                return None;
            }
            Some(if answering.load(Ordering::SeqCst) {
                res(
                    json!({ "ok": true, "pr": { "url": "https://github.com/x/y/pull/9" } }),
                    200,
                )
            } else {
                res(json!({}), 502)
            })
        }));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        let told: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        let _off = s.on_recomp_delivered(move |id, state, _pr_url, _refused| {
            heard.lock().push(json!({ "id": id, "state": state }));
        });
        assert_eq!(
            s.submit_recomp(zelda()).await.state,
            Some(AddedRecompState::Queued)
        );
        up.store(true, Ordering::SeqCst);
        // A flush runs; the second add is queued while it does and goes with it.
        let flush = s.flush_queue(true);
        let second = s.submit_recomp(other());
        flush.await;
        let r = second.await;
        assert_eq!(
            Value::Array(told.lock().clone()),
            json!([
                { "id": "github:zeldaret/mm", "state": "suggested" },
                { "id": "github:a/b", "state": "suggested" }
            ])
        );
        assert_eq!(
            r,
            RecompSendResult {
                state: None,
                pr_url: None,
                refused: None,
            }
        );
        ctx.finish().await;
    }

    #[tokio::test]
    async fn tells_its_listeners_when_adds_start_being_sent_suggest_my_edits_switched_on() {
        let ctx = Ctx::new();
        ctx.push(with_relay());
        ctx.push(relay(200, json!({ "ok": true }), &sent_list()));
        let s = ctx.create();
        s.start().await.unwrap();
        s.sync().await;
        s.set_config(suggest_patch(false)).await.unwrap();
        let on = Arc::new(AtomicUsize::new(0));
        let count = on.clone();
        let _off = s.on_sending_recomps(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        s.set_config(suggest_patch(false)).await.unwrap();
        assert_eq!(on.load(Ordering::SeqCst), 0);
        s.set_config(suggest_patch(true)).await.unwrap();
        assert_eq!(on.load(Ordering::SeqCst), 1);
        s.set_config(suggest_patch(true)).await.unwrap();
        assert_eq!(on.load(Ordering::SeqCst), 1);
        ctx.finish().await;
    }

    #[tokio::test]
    async fn keeps_waiting_recompilations_in_queue_json_and_a_queue_without_them_still_loads() {
        let ctx = Ctx::new();
        let waiting = |patch: Value| {
            patched(
                json!({
                    "id": "github:zeldaret/mm",
                    "repo": "ZeldaRET/mm",
                    "game": "Majora's Mask",
                    "systemId": "n64",
                    "blurb": "A PC port."
                }),
                patch,
            )
        };
        ctx.write(
            "queue.json",
            &json!({
                "version": 1,
                "items": [],
                "recomps": [
                    waiting(json!({ "queuedAt": "2026-11-16T00:00:00Z", "attempts": 2 })),
                    waiting(json!({ "id": "github:wrong/id" })),
                    waiting(json!({ "id": "github:a/b", "repo": "a/b", "systemId": "nope" }))
                ]
            }),
        );
        ctx.write(
            "config.json",
            &json!({ "version": 1, "clientId": "client-0001", "relayUrl": "", "suggestEdits": false }),
        );
        let s = ctx.create();
        s.start().await.unwrap();
        assert_eq!(s.queued_recomp_ids(), ["github:zeldaret/mm"]);
        s.dispose().await;
        ctx.write("queue.json", &json!({ "version": 1, "items": [] }));
        let older = ctx.create();
        older.start().await.unwrap();
        assert_eq!(older.queued_recomp_ids(), Vec::<String>::new());
        ctx.finish().await;
    }
}
