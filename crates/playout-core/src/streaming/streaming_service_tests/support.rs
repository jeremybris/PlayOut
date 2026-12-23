//! What the streaming service's tests share: a PC with fakes around its service, the fakes themselves, and a few helpers
//! over them.

pub use std::path::{Path, PathBuf};
pub use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
pub use std::sync::Arc;
pub use std::time::Duration;

pub use parking_lot::Mutex;
pub use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName, Settings, SourceId};
pub use serde_json::{json, Value};
pub use tokio_util::sync::CancellationToken;

pub use super::super::host_client::{
    DownloadOptions, HostConnection, HostMedia, HostRequestError, LibraryAt, PairResponse,
    PreparedStream,
};
pub use super::super::host_server::{
    ClientRecord, HostHandlers, HostInfo, RequestContext, RomFile, RomFileList, RomFilesOptions,
    StreamLastError, StreamStatus,
};
pub use super::super::moonlight::MoonlightChild;
pub use super::super::secrets::{SecretsStore, StoredClient, StoredHost};
pub use super::super::streaming_service::{PartialStreamingIo, StreamingService};
pub use crate::installs::queue::{InstallQueue, InstallQueueItem};
pub use crate::logger::Logger;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;

use async_trait::async_trait;
use futures::future::{join_all, BoxFuture};
use futures::FutureExt;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::metadata_edit::MetadataEdit;
use playout_shared::types::{
    GameRecompInfo, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource,
    LaunchResult, PlaySession, StreamingToolStatus, StreamingToolStatusState,
};
use serde::Serialize;

use super::super::discovery::{DiscoveryResponder, DiscoveryResponderDeps, FoundHost};
use super::super::emulation_sync::types::{
    EmulationCommit, EmulationDelete, EmulationManifest, EmulationTransport,
};
use super::super::firewall::HostFirewall;
use super::super::host_client::{
    ConnectOptions, DownloadSession, FavoritesAnswer, HostClient, IgdbLoginAnswer,
    LibraryTabsAnswer, PlaytimeAnswer, PlaytimeRequest, ProbeResult, ReviewScoresAnswer,
    SteamAchievementsAnswer, SteamAchievementsRequest,
};
use super::super::host_server::{HostServer, HostServerDeps, MediaKindParam, MoonlightPairAnswer};
use super::super::library_tabs_sync::LibraryTabsSettings;
use super::super::moonlight::{Moonlight, MoonlightDeps, MoonlightPairing, MoonlightStreamOptions};
use super::super::secrets::create_secrets_store;
use super::super::stream_launch::{StreamLaunchServer, StreamLaunchServerDeps};
use super::super::streaming_service::{
    create_streaming_service, ImportFromHostUpdate, OptionalLibraryPart, ScreenSize,
    StreamingAchievements, StreamingLibrary, StreamingScan, StreamingServiceDeps,
    StreamingServiceDepsIgdbLogin, StreamingServiceDepsLibraryTabs, StreamingServiceDepsPlaytime,
    StreamingServiceDepsSteamAchievements, SyncedSession,
};
use super::super::sunshine::{
    ApprovePairingOptions, PendingPairing, Sunshine, SunshineConfig, SunshineDeps,
};
use super::super::tls::HostCertificate;
use super::super::tools::{InstalledTool, OnToolProgress};
use super::super::upnp::{
    DeletePortMappingRequest, PortMappingLease, PortMappingRequest, UpnpClient, UpnpGateway,
    UpnpGatewayActions,
};
use crate::accounts::token_store::TokenCrypto;
use crate::emulation::disc_id::ChdReader;
use crate::emulator_setup::download::AbortError;
use crate::events::EventBus;
use crate::installs::queue::{
    create_install_queue, InstallQueueDeps, InstallQueueOutcome, InstallQueueRunner,
    InstallQueueStart, InstallQueueStartOptions,
};
use crate::launcher::types::{
    ChildProcess, LaunchOptions, LauncherService, RunningGame, TrackOptions, WindowController,
};
use crate::scrapers::review_scores::SyncedIgdbFill;
use crate::services::library_service::{
    ApplyMetadataOptions, ApplyMetadataUpdate, SyncedLastPlayed,
};

// --- running a test ----------------------------------------------------------------------------------------------------

/// Clones the names into the expression after them: `with!([calls] move || calls.push("x"))`.
macro_rules! with {
    ([$($name:ident),* $(,)?] $value:expr) => {{
        $(let $name = $name.clone();)*
        $value
    }};
}
pub(super) use with;

#[derive(Default)]
struct Made {
    queues: Vec<Arc<InstallQueue>>,
    services: Vec<StreamingService>,
    dirs: Vec<tempfile::TempDir>,
}

thread_local! {
    /// What the test on this thread made, to be ended after it.
    static MADE: RefCell<Made> = RefCell::default();
}

fn made<T>(with: impl FnOnce(&mut Made) -> T) -> T {
    MADE.with(|made| with(&mut made.borrow_mut()))
}

fn run_with(mut runtime: tokio::runtime::Builder, test: impl Future<Output = ()>) {
    let runtime = runtime.enable_all().build().unwrap();
    runtime.block_on(async {
        Box::pin(test).await;
        let Made {
            queues,
            services,
            dirs,
        } = made(std::mem::take);
        join_all(queues.iter().map(|queue| queue.dispose())).await;
        join_all(services.iter().map(|service| service.dispose())).await;
        drop(dirs);
    });
}

/// Runs a test on one thread, then ends the queues and services it made and removes its folders (`afterEach`).
pub fn run(test: impl Future<Output = ()>) {
    run_with(tokio::runtime::Builder::new_current_thread(), test);
}

/// As [`run`], with the clock of the timers standing still until everything waits (`vi.useFakeTimers`).
pub fn run_paused(test: impl Future<Output = ()>) {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.start_paused(true);
    run_with(runtime, test);
}

/// A new folder, removed after the test.
pub fn temp_dir() -> PathBuf {
    let dir = tempfile::Builder::new()
        .prefix("playout-streaming-")
        .tempdir()
        .unwrap();
    let path = dir.path().to_path_buf();
    made(|made| made.dirs.push(dir));
    path
}

pub async fn later(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

const WAIT: Duration = Duration::from_secs(10);

/// Waits until `check` holds.
#[track_caller]
pub fn until(mut check: impl FnMut() -> bool) -> impl Future<Output = ()> {
    let from = std::panic::Location::caller();
    async move {
        let end = std::time::Instant::now() + WAIT;
        while !check() {
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting at {from}"
            );
            later(10).await;
        }
    }
}

/// `vi.waitFor` over something that takes a call: waits until what `read` answers is as `good` wants it.
#[track_caller]
pub fn wait_for<T: std::fmt::Debug, F: Future<Output = T>>(
    mut read: impl FnMut() -> F,
    good: impl Fn(&T) -> bool,
) -> impl Future<Output = T> {
    let from = std::panic::Location::caller();
    async move {
        let end = std::time::Instant::now() + WAIT;
        loop {
            let value = read().await;
            if good(&value) {
                return value;
            }
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting at {from}; last: {value:?}"
            );
            later(10).await;
        }
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `Date.parse`.
#[track_caller]
pub fn ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .unwrap_or_else(|err| panic!("{iso}: {err}"))
        .timestamp_millis()
}

/// `new Date(ms).toISOString()`.
pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

// --- comparing ---------------------------------------------------------------------------------------------------------

pub fn js(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn holds(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|a| holds(a, value))),
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len() && actual.iter().zip(expected).all(|(a, e)| holds(a, e))
        }
        (Value::Number(actual), Value::Number(expected)) => actual.as_f64() == expected.as_f64(),
        _ => actual == expected,
    }
}

/// `expect(actual).toMatchObject(expected)`: every field named in `expected`, at any depth.
#[track_caller]
pub fn assert_has(actual: impl Serialize, expected: Value) {
    let actual = js(actual);
    assert!(
        holds(&actual, &expected),
        "\n  actual: {actual}\nexpected: {expected}"
    );
}

/// `expect(actual).toEqual(expected)` for JSON: the same fields, numbers by value.
#[track_caller]
pub fn assert_same(actual: impl Serialize, expected: Value) {
    let actual = js(actual);
    assert!(
        holds(&actual, &expected) && holds(&expected, &actual),
        "\n  actual: {actual}\nexpected: {expected}"
    );
}

/// `toMatchObject` as a question.
pub fn has(actual: impl Serialize, expected: Value) -> bool {
    holds(&js(actual), &expected)
}

/// `expect(actual).not.toHaveProperty(name)`.
#[track_caller]
pub fn assert_lacks(actual: impl Serialize, name: &str) {
    let actual = js(actual);
    assert!(actual.is_object(), "not an object: {actual}");
    assert!(actual.get(name).is_none(), "{name} in {actual}");
}

/// `expect(text).toMatch(pattern)`.
#[track_caller]
pub fn assert_match(text: &str, pattern: &str) {
    assert!(
        regex::Regex::new(pattern).unwrap().is_match(text),
        "{text:?} does not match {pattern:?}"
    );
}

/// `expect(..).rejects.toThrow(pattern)`.
#[track_caller]
pub fn assert_fails<T: std::fmt::Debug>(result: anyhow::Result<T>, pattern: &str) {
    match result {
        Ok(value) => panic!("no failure, but {value:?}"),
        Err(err) => assert_match(&err.to_string(), pattern),
    }
}

/// The texts of `items`, sorted.
pub fn sorted<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> Vec<String> {
    let mut items: Vec<String> = items.into_iter().map(|x| x.as_ref().to_string()).collect();
    items.sort();
    items
}

pub fn paths(files: &[RomFile]) -> Vec<&str> {
    files.iter().map(|f| f.path.as_str()).collect()
}

/// What a fake was called with, in order.
pub struct Calls<T>(Arc<Mutex<Vec<T>>>);

impl<T> Default for Calls<T> {
    fn default() -> Self {
        Calls(Arc::default())
    }
}

impl<T> Clone for Calls<T> {
    fn clone(&self) -> Self {
        Calls(self.0.clone())
    }
}

impl<T: Clone> Calls<T> {
    pub fn push(&self, call: impl Into<T>) {
        self.0.lock().push(call.into());
    }

    pub fn list(&self) -> Vec<T> {
        self.0.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.0.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn at(&self, index: usize) -> T {
        self.0.lock()[index].clone()
    }

    pub fn last(&self) -> Option<T> {
        self.0.lock().last().cloned()
    }

    pub fn clear(&self) {
        self.0.lock().clear();
    }

    pub fn any(&self, check: impl FnMut(&T) -> bool) -> bool {
        self.0.lock().iter().any(check)
    }

    pub fn count(&self, mut check: impl FnMut(&T) -> bool) -> usize {
        self.0.lock().iter().filter(|call| check(call)).count()
    }
}

impl Calls<String> {
    pub fn has(&self, call: &str) -> bool {
        self.any(|c| c == call)
    }

    #[track_caller]
    pub fn assert_has(&self, call: &str) {
        assert!(self.has(call), "no {call:?} in {:?}", self.list());
    }

    #[track_caller]
    pub fn assert_lacks(&self, call: &str) {
        assert!(!self.has(call), "{call:?} in {:?}", self.list());
    }
}

/// The payloads of an event, as JSON.
pub type Seen = Calls<Value>;

impl Calls<Value> {
    /// The `state` of each.
    pub fn states(&self) -> Vec<String> {
        self.texts("state")
    }

    /// The text `field` of each that has one.
    pub fn texts(&self, field: &str) -> Vec<String> {
        self.list()
            .iter()
            .filter_map(|v| Some(v.get(field)?.as_str()?.to_string()))
            .collect()
    }

    pub fn has_state(&self, state: &str) -> bool {
        self.any(|v| v["state"] == state)
    }

    /// Waits until a download is no longer only downloading.
    #[track_caller]
    pub fn settled(&self) -> impl Future<Output = ()> {
        let seen = self.clone();
        until(move || seen.any(|p| p["state"] != "downloading"))
    }
}

pub fn recorder(events: &EventBus, name: PlayOutEventName) -> Seen {
    let seen = Seen::default();
    drop(events.on(
        name,
        with!([seen] move |event| seen.push(event.payload_json().unwrap())),
    ));
    seen
}

/// Sends an event with this payload.
#[track_caller]
pub fn emit(s: &Setup, name: PlayOutEventName, payload: Value) {
    s.events
        .emit(PlayOutEvent::from_payload_json(name, payload).unwrap());
}

/// The library changed (a scan).
pub fn library_changed(s: &Setup) {
    emit(
        s,
        PlayOutEventName::LibraryChanged,
        json!({ "reason": "scan" }),
    );
}

// --- games -------------------------------------------------------------------------------------------------------------

/// A game as JSON (what a host sends): `partial` over a plain installed game.
pub fn game_json(partial: Value) -> Value {
    let text = |name: &str| partial[name].as_str().unwrap().to_string();
    let (id, source, title) = (text("id"), text("source"), text("title"));
    let mut game = json!({
        "id": id,
        "source": source,
        "title": title,
        "externalId": id.split_once(':').map_or("", |(_, rest)| rest),
        "platformId": if source == "rom" { "snes" } else { &source },
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    let fields = game.as_object_mut().unwrap();
    for (name, value) in partial.as_object().unwrap() {
        fields.insert(name.clone(), value.clone());
    }
    game
}

pub fn game(partial: Value) -> Game {
    serde_json::from_value(game_json(partial)).unwrap()
}

/// A Steam game.
pub fn steam(id: &str, title: &str) -> Game {
    game(json!({ "id": id, "source": "steam", "title": title }))
}

/// A ROM game.
pub fn rom(id: &str, title: &str, external_id: &str) -> Game {
    game(json!({ "id": id, "source": "rom", "title": title, "externalId": external_id }))
}

/// A game as a host offers it: `partial` (with the offer's own fields) over a plain game without art.
pub fn offered(partial: Value) -> Value {
    let mut game = json!({ "mediaKinds": [] });
    let fields = game.as_object_mut().unwrap();
    for (name, value) in partial.as_object().unwrap() {
        fields.insert(name.clone(), value.clone());
    }
    game_json(game)
}

/// A ROM game as a host offers it.
pub fn offered_rom(id: &str, title: &str, external_id: &str) -> Value {
    offered(json!({ "id": id, "source": "rom", "title": title, "externalId": external_id }))
}

/// `rom:snes:<x>` for each, as a host offers them.
pub fn offered_roms(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|x| {
            offered_rom(
                &format!("rom:snes:{x}"),
                &x.to_uppercase(),
                &format!("snes/{x}.sfc"),
            )
        })
        .collect()
}

/// A PC's games: the library's own list, for the test to change.
#[derive(Clone, Default)]
pub struct Games(Arc<Mutex<Vec<Game>>>);

impl From<Vec<Game>> for Games {
    fn from(games: Vec<Game>) -> Self {
        Games(Arc::new(Mutex::new(games)))
    }
}

impl Games {
    pub fn list(&self) -> Vec<Game> {
        self.0.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.0.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&self, game: Game) {
        self.0.lock().push(game);
    }

    pub fn at(&self, index: usize) -> Game {
        self.0.lock()[index].clone()
    }

    pub fn get(&self, id: &str) -> Option<Game> {
        self.0.lock().iter().find(|g| g.id == id).cloned()
    }

    /// Changes the game with this id; None without one.
    pub fn edit<T>(&self, id: &str, change: impl FnOnce(&mut Game) -> T) -> Option<T> {
        self.0.lock().iter_mut().find(|g| g.id == id).map(change)
    }
}

// --- hooks: what a fake does instead ------------------------------------------------------------------------------------

/// What a fake does for one call in place of its plain answer.
pub type Hook<A, T> = Option<HookFn<A, T>>;
pub type HookFn<A, T> = Arc<dyn Fn(A) -> BoxFuture<'static, T> + Send + Sync>;

pub fn hook<A, T, F, Fut>(call: F) -> Hook<A, T>
where
    F: Fn(A) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    Some(Arc::new(move |args| call(args).boxed()))
}

/// A hook that answers without waiting.
pub fn answers<A: 'static, T: Send + 'static>(
    call: impl Fn(A) -> T + Send + Sync + 'static,
) -> Hook<A, T> {
    Some(Arc::new(move |args| {
        futures::future::ready(call(args)).boxed()
    }))
}

async fn ask<A, T>(hook: &Hook<A, T>, args: A, plain: impl FnOnce() -> T) -> T {
    match hook {
        Some(call) => call(args).await,
        None => plain(),
    }
}

// --- the PC around the service ------------------------------------------------------------------------------------------

struct Crypto;

impl TokenCrypto for Crypto {
    fn is_encryption_available(&self) -> bool {
        true
    }

    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
        Ok(format!("enc:{plain_text}").into_bytes())
    }

    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
        Ok(String::from_utf8_lossy(encrypted)[4..].to_string())
    }
}

pub fn secrets_in(dir: &Path) -> Arc<dyn SecretsStore> {
    Arc::new(create_secrets_store(
        dir.join("secrets.json"),
        Logger::silent(),
        Some(Arc::new(Crypto)),
    ))
}

/// The secrets of a PC paired with these hosts (id, address).
pub async fn paired_secrets(dir: &Path, hosts: &[(&str, &str)]) -> Arc<dyn SecretsStore> {
    let secrets = secrets_in(dir);
    secrets.load().await.unwrap();
    let hosts: Vec<StoredHost> = hosts
        .iter()
        .map(|(id, address)| StoredHost {
            id: id.to_string(),
            name: if *id == "host-1" {
                "Living Room"
            } else {
                "Office"
            }
            .to_string(),
            fingerprint: "cd".repeat(32),
            token: "token-token-token-token".to_string(),
            lan_address: Some(address.to_string()),
            port: 47900,
            paired_at: "2026-11-01T00:00:00.000Z".to_string(),
            ..Default::default()
        })
        .collect();
    secrets
        .update(Box::new(move |d| d.hosts.extend(hosts)))
        .await
        .unwrap();
    secrets
}

/// The secrets of a PC paired with host-1 at 192.168.1.5.
pub async fn paired(dir: &Path) -> Arc<dyn SecretsStore> {
    paired_secrets(dir, &[("host-1", "192.168.1.5")]).await
}

/// host-1 is this PC's client as well.
pub async fn also_client(secrets: &Arc<dyn SecretsStore>) {
    secrets
        .update(Box::new(|d| {
            d.clients.push(StoredClient {
                id: "host-1".to_string(),
                name: "Living Room".to_string(),
                token_hash: "ab".repeat(32),
                paired_at: "2026-11-01T00:00:00.000Z".to_string(),
                ..Default::default()
            })
        }))
        .await
        .unwrap();
}

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

/// The settings of a PC, in memory: a write tells the listeners at once, as the store does.
pub struct FakeSettings {
    value: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(usize, SettingsListener)>>>,
    next: AtomicUsize,
}

impl FakeSettings {
    /// The settings as they are.
    pub fn now(&self) -> Settings {
        self.value.lock().clone()
    }

    pub fn set(&self, change: impl FnOnce(&mut Settings)) {
        let settings = {
            let mut value = self.value.lock();
            change(&mut value);
            value.clone()
        };
        let listeners: Vec<SettingsListener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&settings);
        }
    }
}

impl LibraryTabsSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.value.lock().clone()
    }

    fn on_change(&self, listener: SettingsListener) -> Unsubscribe {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Box::new(move || listeners.lock().retain(|(other, _)| *other != id))
    }
}

/// LibraryService's parts a test gives; a part it leaves out is one the library does not have.
#[derive(Clone, Default)]
pub struct LibraryParts {
    pub cloud_fields: Option<Arc<dyn Fn(&Game) -> Option<MetadataEdit> + Send + Sync>>,
    pub view_remote: Option<Arc<dyn Fn(Game) -> Game + Send + Sync>>,
    pub on_remote_view_change:
        Option<Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) -> Unsubscribe + Send + Sync>>,
    pub adopt_remote_metadata_edit: Option<Arc<dyn Fn(&str, Option<&str>) -> bool + Send + Sync>>,
    pub apply_metadata:
        Option<Arc<dyn Fn(&str, ApplyMetadataUpdate, ApplyMetadataOptions) + Send + Sync>>,
    pub set_synced_favorite: Option<Arc<dyn Fn(&str, bool, i64) -> bool + Send + Sync>>,
    pub on_user_favorite:
        Option<Arc<dyn Fn(Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe + Send + Sync>>,
    pub all_sessions: Option<Arc<dyn Fn() -> Vec<PlaySession> + Send + Sync>>,
    pub add_synced_sessions: Option<Arc<dyn Fn(&[SyncedSession], &str) -> usize + Send + Sync>>,
    pub set_synced_last_played: Option<Arc<dyn Fn(&[SyncedLastPlayed]) -> usize + Send + Sync>>,
}

struct FakeLibrary {
    games: Games,
    parts: LibraryParts,
}

impl StreamingLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.list()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.get(id)
    }

    fn has(&self, part: OptionalLibraryPart) -> bool {
        match part {
            OptionalLibraryPart::SetSyncedFavorite => self.parts.set_synced_favorite.is_some(),
            OptionalLibraryPart::AllSessions => self.parts.all_sessions.is_some(),
            OptionalLibraryPart::AddSyncedSessions => self.parts.add_synced_sessions.is_some(),
            OptionalLibraryPart::SetSyncedLastPlayed => self.parts.set_synced_last_played.is_some(),
        }
    }

    fn cloud_fields(&self, game: &Game) -> Option<MetadataEdit> {
        self.parts.cloud_fields.as_ref()?(game)
    }

    fn view_remote(&self, game: Game) -> Game {
        match &self.parts.view_remote {
            Some(view) => view(game),
            None => game,
        }
    }

    fn on_remote_view_change(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Unsubscribe {
        match &self.parts.on_remote_view_change {
            Some(on) => on(listener),
            None => Box::new(|| {}),
        }
    }

    fn adopt_remote_metadata_edit(&self, local_id: &str, host_game_id: Option<&str>) -> bool {
        self.parts
            .adopt_remote_metadata_edit
            .as_ref()
            .is_some_and(|adopt| adopt(local_id, host_game_id))
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: ApplyMetadataUpdate,
        options: ApplyMetadataOptions,
    ) -> anyhow::Result<()> {
        if let Some(apply) = &self.parts.apply_metadata {
            apply(id, update, options);
        }
        Ok(())
    }

    fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool {
        self.parts
            .set_synced_favorite
            .as_ref()
            .is_some_and(|set| set(id, favorite, at_ms))
    }

    fn on_user_favorite(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        match &self.parts.on_user_favorite {
            Some(on) => on(listener),
            None => Box::new(|| {}),
        }
    }

    fn all_sessions(&self) -> Vec<PlaySession> {
        self.parts
            .all_sessions
            .as_ref()
            .map(|all| all())
            .unwrap_or_default()
    }

    fn add_synced_sessions(&self, sessions: &[SyncedSession], from: &str) -> usize {
        self.parts
            .add_synced_sessions
            .as_ref()
            .map_or(0, |add| add(sessions, from))
    }

    fn set_synced_last_played(&self, entries: &[SyncedLastPlayed]) -> usize {
        self.parts
            .set_synced_last_played
            .as_ref()
            .map_or(0, |set| set(entries))
    }
}

pub struct FakeLauncher {
    pub answer: Mutex<LaunchResult>,
    pub launched: Calls<(String, Option<LaunchOptions>)>,
    pub stopped: Calls<String>,
    running: Mutex<Option<RunningGame>>,
}

impl FakeLauncher {
    /// This game runs now (None: none).
    pub fn set_running(&self, game_id: Option<&str>) {
        *self.running.lock() = game_id.map(|id| RunningGame {
            game_id: id.to_string(),
            ..Default::default()
        });
    }
}

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        self.launched.push((game.id.clone(), options));
        self.answer.lock().clone()
    }

    fn running(&self) -> Option<RunningGame> {
        self.running.lock().clone()
    }

    fn track(&self, _game: &Game, _child: ChildProcess, _options: Option<TrackOptions>) {}

    async fn stop(&self, game_id: &str) -> bool {
        self.stopped.push(game_id);
        true
    }

    fn dispose(&self) {}
}

#[derive(Default)]
pub struct FakeWindow {
    pub minimized: AtomicUsize,
    pub restored: AtomicUsize,
}

impl WindowController for FakeWindow {
    fn minimize(&self) {
        self.minimized.fetch_add(1, Ordering::SeqCst);
    }

    fn restore(&self) {
        self.restored.fetch_add(1, Ordering::SeqCst);
    }

    fn is_minimized(&self) -> bool {
        false
    }

    fn focus(&self) {}

    fn is_visible(&self) -> bool {
        true
    }
}

#[derive(Default)]
pub struct FakeScan {
    pub runs: Calls<Option<Vec<SourceId>>>,
    on_run: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeScan {
    /// What a scan finds.
    pub fn on_run(&self, run: impl Fn() + Send + Sync + 'static) {
        *self.on_run.lock() = Some(Arc::new(run));
    }

    /// Each scan adds this game to the PC's.
    pub fn finds(&self, games: &Games, game: Game) {
        let games = games.clone();
        self.on_run(move || games.push(game.clone()));
    }
}

#[async_trait]
impl StreamingScan for FakeScan {
    async fn run(&self, ids: Option<Vec<SourceId>>) -> anyhow::Result<()> {
        self.runs.push(ids);
        let run = self.on_run.lock().clone();
        if let Some(run) = run {
            run();
        }
        Ok(())
    }
}

/// A Sunshine that notes its calls; `ensure_installed` and `unpair_all` may do something else.
#[derive(Clone, Default)]
pub struct FakeSunshine {
    pub calls: Calls<String>,
    pub ensure_installed: Hook<(), anyhow::Result<InstalledTool>>,
    pub unpair_all: Hook<(), anyhow::Result<()>>,
    pub running: Arc<AtomicBool>,
}

impl FakeSunshine {
    pub fn new(calls: &Calls<String>) -> Self {
        FakeSunshine {
            calls: calls.clone(),
            ..Default::default()
        }
    }

    pub fn io(self) -> Option<Arc<dyn Fn(SunshineDeps) -> Arc<dyn Sunshine> + Send + Sync>> {
        Some(Arc::new(move |_| Arc::new(self.clone())))
    }
}

#[async_trait]
impl Sunshine for FakeSunshine {
    fn status(&self) -> StreamingToolStatus {
        tool_status(if self.running() {
            StreamingToolStatusState::Running
        } else {
            StreamingToolStatusState::Installed
        })
    }

    async fn ensure_installed(
        &self,
        _on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool> {
        ask(&self.ensure_installed, (), || {
            self.calls.push("sunshine.ensureInstalled");
            Ok(installed_tool("v1"))
        })
        .await
    }

    async fn configure(&self, config: &SunshineConfig) -> anyhow::Result<()> {
        self.calls
            .push(format!("sunshine.configure name={}", config.name));
        Ok(())
    }

    async fn ensure_credentials(&self) -> anyhow::Result<()> {
        self.calls.push("sunshine.ensureCredentials");
        Ok(())
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.calls.push("sunshine.start");
        self.running.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self) {
        if self.running.swap(false, Ordering::SeqCst) {
            self.calls.push("sunshine.stop");
        }
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    async fn port_in_use(&self) -> bool {
        false
    }

    async fn api(
        &self,
        _path: &str,
        _method: Option<&str>,
        _body: Option<Value>,
    ) -> anyhow::Result<Value> {
        Ok(json!({}))
    }

    async fn pending_pairings(&self) -> anyhow::Result<Vec<PendingPairing>> {
        Ok(Vec::new())
    }

    async fn approve_pairing(&self, options: ApprovePairingOptions) -> anyhow::Result<bool> {
        self.calls.push(format!("sunshine.approve {}", options.pin));
        Ok(true)
    }

    async fn close_app(&self) -> anyhow::Result<()> {
        self.calls.push("sunshine.closeApp");
        Ok(())
    }

    async fn unpair_all(&self) -> anyhow::Result<()> {
        ask(&self.unpair_all, (), || Ok(())).await
    }

    async fn controller_driver_installed(&self) -> bool {
        true
    }

    fn dispose(&self) {}
}

fn tool_status(state: StreamingToolStatusState) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version: None,
        percent: None,
        error: None,
    }
}

fn installed_tool(tag: &str) -> InstalledTool {
    InstalledTool {
        tag: tag.to_string(),
        asset: "a".to_string(),
        sha256: "x".to_string(),
        ..Default::default()
    }
}

/// A process that ends when it is told to (`emit_exit`), or killed.
pub fn fake_child() -> MoonlightChild {
    let process = ChildProcess::new(None);
    let killed = process.clone();
    MoonlightChild::new(process).with_kill(move || killed.emit_exit(Some(1), None))
}

pub fn finish(child: &MoonlightChild, code: i32) {
    child.emit_exit(Some(code), None);
}

/// A Moonlight whose hosts approve at once; `paired` holds the addresses it is paired with.
#[derive(Clone, Default)]
pub struct FakeMoonlight {
    pub paired: Arc<Mutex<HashSet<String>>>,
    pub pair: Hook<(), anyhow::Result<MoonlightPairing>>,
    pub is_paired: Hook<(), anyhow::Result<bool>>,
    pub stream: Hook<(String, String, MoonlightStreamOptions), anyhow::Result<MoonlightChild>>,
}

impl FakeMoonlight {
    /// Paired with host-1's address already; a stream is this process.
    pub fn streaming(child: &MoonlightChild) -> Self {
        let moonlight = FakeMoonlight {
            stream: answers(with!([child] move |_| Ok(child.clone()))),
            ..Default::default()
        };
        moonlight.paired.lock().insert("192.168.1.5".to_string());
        moonlight
    }

    pub fn io(self) -> Option<Arc<dyn Fn(MoonlightDeps) -> Arc<dyn Moonlight> + Send + Sync>> {
        Some(Arc::new(move |_| Arc::new(self.clone())))
    }
}

pub fn pairing_of(child: MoonlightChild) -> MoonlightPairing {
    let closed = child.clone();
    MoonlightPairing {
        child,
        done: async move {
            closed.closed().await;
        }
        .boxed(),
    }
}

#[async_trait]
impl Moonlight for FakeMoonlight {
    fn status(&self) -> StreamingToolStatus {
        tool_status(StreamingToolStatusState::Installed)
    }

    async fn ensure_installed(
        &self,
        _on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool> {
        Ok(installed_tool("v6"))
    }

    async fn pair(&self, host: &str, _pin: &str) -> anyhow::Result<MoonlightPairing> {
        ask(&self.pair, (), || {
            // The host approves; Moonlight then lists it as paired.
            self.paired.lock().insert(host.to_string());
            Ok(pairing_of(fake_child()))
        })
        .await
    }

    async fn close_window(&self, child: &MoonlightChild, _timeout_ms: Option<u64>) {
        child.kill();
    }

    async fn is_paired(&self, host: &str) -> anyhow::Result<bool> {
        ask(&self.is_paired, (), || {
            Ok(self.paired.lock().contains(host))
        })
        .await
    }

    async fn stream(
        &self,
        host: &str,
        app: &str,
        opts: &MoonlightStreamOptions,
    ) -> anyhow::Result<MoonlightChild> {
        let args = (host.to_string(), app.to_string(), opts.clone());
        ask(&self.stream, args, || Ok(fake_child())).await
    }

    async fn quit(&self, _host: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub struct FakeUpnp(pub Option<UpnpGateway>);

#[async_trait]
impl UpnpClient for FakeUpnp {
    async fn discover(&self, _timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        self.0.clone()
    }
}

pub fn no_upnp() -> Option<Arc<dyn UpnpClient>> {
    Some(Arc::new(FakeUpnp(None)))
}

/// This PC's `now` for the service.
pub fn clock_io(
    now: impl Fn() -> i64 + Send + Sync + 'static,
) -> Option<Arc<dyn Fn() -> i64 + Send + Sync>> {
    Some(Arc::new(now))
}

/// The clock of a test that sets it.
pub fn set_clock(clock: &Arc<AtomicI64>) -> Option<Arc<dyn Fn() -> i64 + Send + Sync>> {
    let clock = clock.clone();
    clock_io(move || clock.load(Ordering::SeqCst))
}

pub type MediaFileFn = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;
pub type ImportFn =
    Arc<dyn Fn(&str, ImportFromHostUpdate) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
pub type RecompFn = Arc<dyn Fn(&Game) -> Option<Option<GameRecompInfo>> + Send + Sync>;
pub type FillLoginsFn = Arc<dyn Fn(playout_shared::types::ScrapersSettingsPatch) + Send + Sync>;
pub type FillScoresFn = Arc<dyn Fn(Vec<SyncedIgdbFill>) -> Vec<String> + Send + Sync>;

/// What a test sets up its PC with; what it leaves out is plain.
#[derive(Default)]
pub struct Options {
    pub settings: Option<Box<dyn FnOnce(&mut Settings)>>,
    pub games: Games,
    pub io: PartialStreamingIo,
    pub host_name: Option<&'static str>,
    pub media_file: Option<MediaFileFn>,
    pub calls: Calls<String>,
    pub secrets: Option<Arc<dyn SecretsStore>>,
    /// Reuse a data folder (a restart).
    pub data_dir: Option<PathBuf>,
    pub import_from_host: Option<ImportFn>,
    /// The Emulation folder (turns the Emulation folder sync on).
    pub emulation_dir: Option<PathBuf>,
    pub read_chd: Option<ChdReader>,
    pub game_id_timeout_ms: Option<u64>,
    pub firewall: Option<Arc<dyn HostFirewall>>,
    /// The queue's and the service's waits for an older run / job of the same game.
    pub settle_wait_ms: Option<u64>,
    pub older_download_wait_ms: Option<u64>,
    pub recomp_for: Option<RecompFn>,
    /// LibraryService's optional parts.
    pub library: LibraryParts,
    pub fill_logins: Option<FillLoginsFn>,
    pub igdb_login: Option<StreamingServiceDepsIgdbLogin>,
    pub fill_review_scores: Option<FillScoresFn>,
    pub steam_achievements: Option<StreamingServiceDepsSteamAchievements>,
    /// The service's logger (default quiet).
    pub log: Option<Logger>,
    pub first_start: Option<bool>,
    /// The Library tabs sync on (its file in the data folder; a winning copy goes into the fake settings), with its
    /// pause after a change.
    pub sync_tabs: Option<Option<u64>>,
    pub favorites_after_change_ms: Option<u64>,
    /// The play time sync on (its state file in the data folder), with its pause after a game.
    pub playtime_after_game_ms: Option<u64>,
    /// This PC's achievements service (a client's host-only games ask for their list).
    pub achievements: Option<Arc<dyn StreamingAchievements>>,
}

pub fn patch(
    change: impl FnOnce(&mut Settings) + 'static,
) -> Option<Box<dyn FnOnce(&mut Settings)>> {
    Some(Box::new(change))
}

/// The ROM folder set.
pub fn roms_in(root: &Path) -> Option<Box<dyn FnOnce(&mut Settings)>> {
    let root = text(root);
    patch(move |s| s.library.roms_root = Some(root))
}

pub fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Hosting switched on.
pub fn hosting_on() -> Option<Box<dyn FnOnce(&mut Settings)>> {
    patch(|s| s.streaming.host_enabled = true)
}

pub struct Setup {
    pub service: StreamingService,
    pub events: EventBus,
    pub settings: Arc<FakeSettings>,
    pub games: Games,
    pub calls: Calls<String>,
    pub launcher: Arc<FakeLauncher>,
    pub window: Arc<FakeWindow>,
    pub scan: Arc<FakeScan>,
    pub install_queue: Arc<InstallQueue>,
}

impl Setup {
    pub fn seen(&self, name: PlayOutEventName) -> Seen {
        recorder(&self.events, name)
    }

    pub fn downloads(&self) -> Seen {
        self.seen(PlayOutEventName::StreamingDownload)
    }

    pub async fn start(&self) {
        self.service.start().await.unwrap();
    }

    /// Started and refreshed.
    pub async fn refreshed(&self) {
        self.start().await;
        self.service.refresh_remote_library().await;
    }

    /// `client.hosts[0]` of the status, as JSON.
    pub async fn host(&self) -> Value {
        js(&self.service.status().await.client.hosts[0])
    }

    pub async fn download(&self, id: &str) {
        self.service.download_remote_rom(id).await.unwrap();
    }

    /// The queue as `<game id>:<state>`.
    pub fn queued(&self) -> Vec<String> {
        self.install_queue
            .list()
            .iter()
            .map(|e| format!("{}:{}", e.game_id, e.state.as_str()))
            .collect()
    }
}

pub async fn setup(options: Options) -> Setup {
    let data_dir = options.data_dir.unwrap_or_else(temp_dir);
    let events = EventBus::default();
    let mut value = default_settings();
    // Hosting is on by default for a new install; these tests switch it on where they host (with fakes for the server).
    value.streaming.host_enabled = false;
    if let Some(change) = options.settings {
        change(&mut value);
    }
    let settings = Arc::new(FakeSettings {
        value: Mutex::new(value),
        listeners: Arc::default(),
        next: AtomicUsize::new(0),
    });
    let launcher = Arc::new(FakeLauncher {
        answer: Mutex::new(LaunchResult {
            ok: true,
            ..Default::default()
        }),
        launched: Calls::default(),
        stopped: Calls::default(),
        running: Mutex::new(None),
    });
    let window = Arc::new(FakeWindow::default());
    let scan = Arc::new(FakeScan::default());
    let install_queue = Arc::new(create_install_queue(InstallQueueDeps {
        state_file: data_dir.join("install-queue.json"),
        events: events.clone(),
        log: Logger::silent(),
        now: None,
        settle_wait_ms: options.settle_wait_ms,
    }));
    made(|made| made.queues.push(install_queue.clone()));

    let mut io = options.io;
    let calls = options.calls;
    io.secrets.get_or_insert_with(|| {
        options
            .secrets
            .clone()
            .unwrap_or_else(|| secrets_in(&data_dir))
    });
    if io.create_sunshine.is_none() {
        io.create_sunshine = FakeSunshine::new(&calls).io();
    }
    if io.create_moonlight.is_none() {
        io.create_moonlight = FakeMoonlight::default().io();
    }
    io.discover_hosts
        .get_or_insert_with(|| Arc::new(|_| futures::future::ready(Vec::new()).boxed()));
    if io.upnp.is_none() {
        io.upnp = no_upnp();
    }
    io.public_ip
        .get_or_insert_with(|| Arc::new(|| futures::future::ready(None).boxed()));
    io.local_addresses
        .get_or_insert_with(|| Arc::new(|| vec!["192.168.1.10".to_string()]));
    io.sleep
        .get_or_insert_with(|| Arc::new(|_| futures::future::ready(()).boxed()));

    let emulation_dir = options.emulation_dir;
    let service = create_streaming_service(StreamingServiceDeps {
        settings: settings.clone(),
        fill_logins: options.fill_logins,
        igdb_login: options.igdb_login,
        fill_review_scores: options.fill_review_scores,
        steam_achievements: options.steam_achievements,
        library_tabs: options
            .sync_tabs
            .map(|after_change_ms| StreamingServiceDepsLibraryTabs {
                file: data_dir.join("library-tabs-sync.json"),
                apply: with!([settings] Arc::new(move |tabs| {
                    settings.set(|s| s.ui.library_tabs = Some(tabs))
                })),
                after_change_ms,
            }),
        first_start: options.first_start,
        library: Arc::new(FakeLibrary {
            games: options.games.clone(),
            parts: options.library,
        }),
        playtime: options
            .playtime_after_game_ms
            .map(|after| StreamingServiceDepsPlaytime {
                file: data_dir.join("playtime-sync.json"),
                after_game_ms: Some(after),
            }),
        favorites_after_change_ms: options.favorites_after_change_ms,
        achievements: options.achievements,
        ra_hash: None,
        remote_retro: None,
        remote_workshop: None,
        recomp_for: options.recomp_for,
        launch_kept: None,
        launcher: launcher.clone(),
        scan: scan.clone(),
        events: events.clone(),
        log: options.log.unwrap_or_else(Logger::silent),
        data_dir: data_dir.clone(),
        app_version: "0.1.0".to_string(),
        app_command: "\"PlayOut.exe\" --stream-launch".to_string(),
        pipe_name: r"\\.\pipe\playout-test".to_string(),
        launch_token_file: data_dir.join("stream-launch.token"),
        window: window.clone(),
        screen_size: Arc::new(|| {
            Some(ScreenSize {
                width: 2560,
                height: 1440,
            })
        }),
        media_file: options.media_file.unwrap_or_else(|| Arc::new(|_| None)),
        host_name: Some(options.host_name.unwrap_or("TESTPC").to_string()),
        import_from_host: options.import_from_host,
        emulation_dir: emulation_dir.map(|dir| {
            let dir: Arc<dyn Fn() -> PathBuf + Send + Sync> = Arc::new(move || dir.clone());
            dir
        }),
        on_emulation_files_changed: None,
        read_chd: options.read_chd,
        game_id_timeout_ms: options.game_id_timeout_ms,
        register_system_platforms: None,
        firewall: options.firewall,
        install_queue: install_queue.clone(),
        older_download_wait_ms: options.older_download_wait_ms,
        io: Some(io),
    });
    made(|made| made.services.push(service.clone()));
    install_queue.begin().await;
    Setup {
        service,
        events,
        settings,
        games: options.games,
        calls,
        launcher,
        window,
        scan,
        install_queue,
    }
}

// --- the host side -----------------------------------------------------------------------------------------------------

/// The router of a host: it notes the ports it opens and closes.
#[derive(Clone, Default)]
pub struct Gateway {
    pub calls: Calls<String>,
    pub external_ip: Option<&'static str>,
    pub add_port_mapping: Hook<PortMappingRequest, anyhow::Result<PortMappingLease>>,
}

#[async_trait]
impl UpnpGatewayActions for Gateway {
    async fn external_ip(&self) -> anyhow::Result<String> {
        Ok(self.external_ip.unwrap_or("203.0.113.5").to_string())
    }

    async fn add_port_mapping(&self, req: PortMappingRequest) -> anyhow::Result<PortMappingLease> {
        ask(&self.add_port_mapping, req.clone(), || {
            self.calls.push(format!(
                "upnp.map {} {} -> {}",
                req.protocol, req.external_port, req.internal_client
            ));
            Ok(PortMappingLease {
                lease_seconds: req.lease_seconds,
            })
        })
        .await
    }

    async fn delete_port_mapping(&self, req: DeletePortMappingRequest) -> anyhow::Result<()> {
        self.calls
            .push(format!("upnp.unmap {} {}", req.protocol, req.external_port));
        Ok(())
    }
}

struct FakeServer {
    calls: Calls<String>,
    port: u16,
}

#[async_trait]
impl HostServer for FakeServer {
    async fn listen(&self) -> anyhow::Result<()> {
        self.calls.push(format!("server.listen {}", self.port));
        Ok(())
    }

    async fn close(&self) {
        self.calls.push("server.close");
    }

    fn port(&self) -> u16 {
        self.port
    }
}

pub struct FakeResponder {
    pub calls: Calls<String>,
    pub port: u16,
}

#[async_trait]
impl DiscoveryResponder for FakeResponder {
    async fn start(&self) -> anyhow::Result<()> {
        self.calls.push(format!("responder.start {}", self.port));
        Ok(())
    }

    async fn stop(&self) {
        self.calls.push("responder.stop");
    }
}

#[derive(Clone, Default)]
pub struct FakePipe {
    pub calls: Calls<String>,
    /// The game its client runs.
    pub active: Arc<Mutex<Option<String>>>,
    pub deps: Arc<Mutex<Option<StreamLaunchServerDeps>>>,
}

#[async_trait]
impl StreamLaunchServer for FakePipe {
    async fn listen(&self) -> anyhow::Result<()> {
        self.calls.push("pipe.listen");
        Ok(())
    }

    async fn close(&self) {
        self.calls.push("pipe.close");
    }

    fn active(&self) -> Option<String> {
        self.active.lock().clone()
    }

    fn drop_client(&self) {
        self.calls.push("pipe.dropClient");
    }
}

impl FakePipe {
    pub fn io(
        &self,
    ) -> Option<Arc<dyn Fn(StreamLaunchServerDeps) -> Arc<dyn StreamLaunchServer> + Send + Sync>>
    {
        let pipe = self.clone();
        Some(Arc::new(move |deps| {
            *pipe.deps.lock() = Some(deps);
            Arc::new(pipe.clone())
        }))
    }
}

/// Fakes for everything hosting opens, recording the order.
pub struct HostFakes {
    pub io: PartialStreamingIo,
    pub server: Arc<Mutex<Option<HostServerDeps>>>,
    pub pipe: FakePipe,
}

impl HostFakes {
    /// What the server of the hosting PC answers with.
    pub fn handlers(&self) -> Arc<dyn HostHandlers> {
        handlers_of(&self.server)
    }
}

pub fn handlers_of(server: &Arc<Mutex<Option<HostServerDeps>>>) -> Arc<dyn HostHandlers> {
    server
        .lock()
        .as_ref()
        .expect("the PC hosts")
        .handlers
        .clone()
}

pub fn responder_io(
    calls: &Calls<String>,
) -> Option<Arc<dyn Fn(DiscoveryResponderDeps) -> Arc<dyn DiscoveryResponder> + Send + Sync>> {
    let calls = calls.clone();
    Some(Arc::new(move |deps: DiscoveryResponderDeps| {
        Arc::new(FakeResponder {
            calls: calls.clone(),
            port: deps.port,
        })
    }))
}

pub fn host_io(calls: &Calls<String>) -> HostFakes {
    host_io_with(Gateway {
        calls: calls.clone(),
        ..Default::default()
    })
}

pub fn host_io_with(gateway: Gateway) -> HostFakes {
    let calls = gateway.calls.clone();
    let server: Arc<Mutex<Option<HostServerDeps>>> = Arc::default();
    let pipe = FakePipe {
        calls: calls.clone(),
        ..Default::default()
    };
    let upnp = FakeUpnp(Some(UpnpGateway {
        location: "http://192.168.1.1/root.xml".to_string(),
        host: "192.168.1.1".to_string(),
        service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
        control_url: "http://192.168.1.1/ctl".to_string(),
        friendly_name: None,
        actions: Arc::new(gateway),
    }));
    let io = PartialStreamingIo {
        certificate: Some(Arc::new(|_| {
            futures::future::ready(Ok(HostCertificate {
                key: "k".to_string(),
                cert: "c".to_string(),
                fingerprint: "ab".repeat(32),
            }))
            .boxed()
        })),
        create_host_server: Some(with!([server, calls] Arc::new(move |deps: HostServerDeps| {
            let port = deps.port;
            *server.lock() = Some(deps);
            Arc::new(FakeServer {
                calls: calls.clone(),
                port,
            })
        }))),
        create_discovery_responder: responder_io(&calls),
        ensure_launch_token: Some(Arc::new(|_| {
            futures::future::ready(Ok("a".repeat(64))).boxed()
        })),
        create_stream_launch_server: pipe.io(),
        upnp: Some(Arc::new(upnp)),
        internal_client: Some(Arc::new(|_| Some("192.168.1.10".to_string()))),
        ..Default::default()
    };
    HostFakes { io, server, pipe }
}

/// A PC that hosts, started, and what its server answers with. `options.io` and `options.calls` are filled in.
pub async fn host_pc(options: Options) -> (Setup, Arc<dyn HostHandlers>) {
    let fakes = host_io(&options.calls);
    let now = options.io.now.clone();
    let change = options.settings;
    let s = setup(Options {
        io: PartialStreamingIo { now, ..fakes.io },
        settings: patch(move |s| {
            s.streaming.host_enabled = true;
            if let Some(change) = change {
                change(s);
            }
        }),
        ..options
    })
    .await;
    s.start().await;
    s.service.idle().await;
    let handlers = handlers_of(&fakes.server);
    (s, handlers)
}

/// A request of this client.
pub fn ctx_named(id: &str, name: &str, address: &str) -> RequestContext {
    RequestContext {
        client: ClientRecord {
            id: id.to_string(),
            name: name.to_string(),
        },
        address: address.to_string(),
    }
}

pub fn ctx_of(id: &str) -> RequestContext {
    ctx_named(id, id, "192.168.1.30")
}

// --- the client side ---------------------------------------------------------------------------------------------------

/// What a download of the fake connection was asked for.
#[derive(Clone)]
pub struct FileRequest {
    pub game_id: String,
    pub path: String,
    pub dest: PathBuf,
    pub options: DownloadOptions,
}

impl FileRequest {
    pub fn from(&self) -> usize {
        self.options.from.unwrap_or(0) as usize
    }

    /// Writes these bytes at the end of the file and says so.
    pub async fn append(&self, data: &[u8]) {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.dest)
            .await
            .unwrap();
        file.write_all(data).await.unwrap();
        file.flush().await.unwrap();
        drop(file);
        if let Some(on_bytes) = &self.options.on_bytes {
            on_bytes(data.len() as u64);
        }
    }

    /// Sends the rest of this content (from where the download goes on).
    pub async fn send(&self, content: &[u8]) -> anyhow::Result<()> {
        self.append(&content[self.from()..]).await;
        Ok(())
    }

    pub fn signal(&self) -> CancellationToken {
        self.options.signal.clone().expect("a signal")
    }

    /// Waits until the download is stopped, then fails as it does.
    pub async fn aborted(&self) -> anyhow::Result<()> {
        self.signal().cancelled().await;
        Err(aborted())
    }
}

/// What a stopped request fails with.
pub fn aborted() -> anyhow::Error {
    AbortError.into()
}

pub type DownloadHook = Hook<FileRequest, anyhow::Result<()>>;
pub type Answer<A, T> = Hook<A, anyhow::Result<T>>;

pub type OpenSession = Arc<dyn Fn() -> Arc<dyn DownloadSession> + Send + Sync>;

/// A download session over one connection; it notes its end.
pub struct FakeSession {
    pub calls: Calls<String>,
    pub download: DownloadHook,
}

#[async_trait]
impl DownloadSession for FakeSession {
    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()> {
        ask(
            &self.download,
            file_request(game_id, path, dest, options),
            || Ok(()),
        )
        .await
    }

    fn connections_opened(&self) -> usize {
        1
    }

    fn close(&self) {
        self.calls.push("close");
    }
}

fn file_request(game_id: &str, path: &str, dest: &Path, options: DownloadOptions) -> FileRequest {
    FileRequest {
        game_id: game_id.to_string(),
        path: path.to_string(),
        dest: dest.to_path_buf(),
        options,
    }
}

/// A host connection over plain answers.
#[derive(Clone, Default)]
pub struct Conn {
    pub info: Answer<(), HostInfo>,
    pub library: Answer<(), Vec<Value>>,
    pub library_at: Answer<(), LibraryAt>,
    pub scan_running: Answer<(), bool>,
    /// The game's id and the image's kind.
    pub media: Answer<(String, String), Option<HostMedia>>,
    pub rom_files: Answer<String, RomFileList>,
    pub download_file: DownloadHook,
    pub download_session: Option<OpenSession>,
    pub prepare_stream: Answer<String, PreparedStream>,
    pub stream_status: Answer<(), StreamStatus>,
    pub logins: Answer<(), Option<Value>>,
    pub igdb_login: Answer<Value, IgdbLoginAnswer>,
    pub review_scores: Answer<(Vec<Value>, i64), Option<ReviewScoresAnswer>>,
    pub steam_achievements: Answer<SteamAchievementsRequest, Option<SteamAchievementsAnswer>>,
    pub library_tabs: Answer<(Value, i64), Option<LibraryTabsAnswer>>,
    pub favorites: Answer<(Vec<Value>, i64), Option<FavoritesAnswer>>,
    pub playtime: Answer<PlaytimeRequest, Option<PlaytimeAnswer>>,
    pub achievements: Answer<String, Option<Value>>,
    pub moonlight_pair: Answer<(), MoonlightPairAnswer>,
    pub unpair: Answer<(), ()>,
    pub emulation: Arc<FakeEmulation>,
}

pub fn host_info() -> HostInfo {
    HostInfo {
        id: "host-1".to_string(),
        name: "Living Room".to_string(),
        version: "1".to_string(),
        fingerprint: "cd".repeat(32),
        external_ip: None,
    }
}

/// The host offers these games.
pub fn library_of(games: Vec<Value>) -> Answer<(), Vec<Value>> {
    answers(move |()| Ok(games.clone()))
}

/// The host lists these files for every game.
pub fn files_of(files: &[(&str, u64)]) -> Answer<String, RomFileList> {
    let list = file_list(files);
    answers(move |_| Ok(list.clone()))
}

pub fn file_list(files: &[(&str, u64)]) -> RomFileList {
    RomFileList {
        files: files
            .iter()
            .map(|(path, size)| RomFile {
                path: path.to_string(),
                size: *size,
                mtime_ms: None,
            })
            .collect(),
        total_bytes: files.iter().map(|(_, size)| size).sum(),
    }
}

/// `rom:snes:<x>` has the one file `snes/<x>.sfc`, of 1 byte.
pub fn one_byte_roms() -> Answer<String, RomFileList> {
    answers(|id: String| {
        let name = id.rsplit(':').next().unwrap_or_default();
        Ok(file_list(&[(&format!("snes/{name}.sfc"), 1)]))
    })
}

/// Every image of the host is this one.
pub fn png() -> Option<HostMedia> {
    Some(HostMedia {
        data: b"png".to_vec(),
        type_: "image/png".to_string(),
    })
}

#[async_trait]
impl HostConnection for Conn {
    async fn info(&self) -> anyhow::Result<HostInfo> {
        ask(&self.info, (), || Ok(host_info())).await
    }

    async fn library(&self) -> anyhow::Result<Vec<Value>> {
        ask(&self.library, (), || Ok(Vec::new())).await
    }

    async fn library_at(&self) -> anyhow::Result<LibraryAt> {
        match &self.library_at {
            Some(library_at) => library_at(()).await,
            // As a host's connection without it: the bare list, no clock.
            None => Ok(LibraryAt {
                games: self.library().await?,
                now: None,
            }),
        }
    }

    async fn scan(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn scan_running(&self) -> anyhow::Result<bool> {
        ask(&self.scan_running, (), || Ok(false)).await
    }

    async fn media(
        &self,
        game_id: &str,
        kind: MediaKindParam,
    ) -> anyhow::Result<Option<HostMedia>> {
        let args = (game_id.to_string(), kind.to_string());
        ask(&self.media, args, || Ok(None)).await
    }

    async fn rom_files(&self, game_id: &str) -> anyhow::Result<RomFileList> {
        ask(&self.rom_files, game_id.to_string(), || {
            Ok(RomFileList::default())
        })
        .await
    }

    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()> {
        let request = file_request(game_id, path, dest, options);
        ask(&self.download_file, request, || Ok(())).await
    }

    fn download_session(&self) -> Option<Arc<dyn DownloadSession>> {
        self.download_session.as_ref().map(|open| open())
    }

    async fn prepare_stream(&self, game_id: &str) -> anyhow::Result<PreparedStream> {
        ask(&self.prepare_stream, game_id.to_string(), || {
            Ok(prepared_stream())
        })
        .await
    }

    async fn stop_stream(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream_status(&self) -> anyhow::Result<StreamStatus> {
        ask(&self.stream_status, (), || Ok(StreamStatus::default())).await
    }

    async fn logins(&self) -> anyhow::Result<Option<Value>> {
        ask(&self.logins, (), || Ok(None)).await
    }

    async fn igdb_login(&self, login: &Value) -> anyhow::Result<IgdbLoginAnswer> {
        ask(&self.igdb_login, login.clone(), || Ok(IgdbLoginAnswer::Old)).await
    }

    async fn review_scores(
        &self,
        scores: &[Value],
        now: i64,
    ) -> anyhow::Result<Option<ReviewScoresAnswer>> {
        ask(&self.review_scores, (scores.to_vec(), now), || Ok(None)).await
    }

    async fn steam_achievements(
        &self,
        body: &SteamAchievementsRequest,
    ) -> anyhow::Result<Option<SteamAchievementsAnswer>> {
        ask(&self.steam_achievements, body.clone(), || Ok(None)).await
    }

    async fn library_tabs(
        &self,
        doc: &Value,
        now: i64,
    ) -> anyhow::Result<Option<LibraryTabsAnswer>> {
        ask(&self.library_tabs, (doc.clone(), now), || Ok(None)).await
    }

    async fn favorites(
        &self,
        entries: &[Value],
        now: i64,
    ) -> anyhow::Result<Option<FavoritesAnswer>> {
        ask(&self.favorites, (entries.to_vec(), now), || Ok(None)).await
    }

    async fn playtime(&self, request: &PlaytimeRequest) -> anyhow::Result<Option<PlaytimeAnswer>> {
        ask(&self.playtime, request.clone(), || Ok(None)).await
    }

    async fn achievements(&self, game_id: &str) -> anyhow::Result<Option<Value>> {
        ask(&self.achievements, game_id.to_string(), || Ok(None)).await
    }

    async fn moonlight_pair(&self, _pin: Option<&str>) -> anyhow::Result<MoonlightPairAnswer> {
        ask(&self.moonlight_pair, (), || {
            Ok(MoonlightPairAnswer {
                ok: true,
                error: None,
            })
        })
        .await
    }

    async fn unpair(&self) -> anyhow::Result<()> {
        ask(&self.unpair, (), || Ok(())).await
    }

    fn emulation(&self) -> Arc<dyn EmulationTransport> {
        self.emulation.clone()
    }
}

pub fn prepared_stream() -> PreparedStream {
    PreparedStream {
        app: "PlayOut".to_string(),
        sunshine_port: 47989,
        warning: None,
    }
}

/// A host's Emulation folder: `asked` counts its lists, `refuses` answers them with this refusal.
#[derive(Default)]
pub struct FakeEmulation {
    pub asked: AtomicUsize,
    pub manifest: Mutex<Option<EmulationManifest>>,
    pub refuses: Mutex<Option<HostRequestError>>,
}

pub fn manifest_of(root: &str, folder_id: &str, now: i64) -> EmulationManifest {
    EmulationManifest {
        root: root.to_string(),
        folder_id: folder_id.to_string(),
        now: now as f64,
        files: Vec::new(),
        unsettled: Vec::new(),
        linked: Vec::new(),
        excluded: Vec::new(),
    }
}

impl FakeEmulation {
    /// An empty folder of a host whose clock is this PC's.
    pub fn empty_host_folder() -> Arc<Self> {
        Arc::new(FakeEmulation {
            manifest: Mutex::new(Some(manifest_of(r"D:\Emulation", "host-folder", now_ms()))),
            ..Default::default()
        })
    }

    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl EmulationTransport for FakeEmulation {
    async fn manifest(
        &self,
        _signal: Option<&CancellationToken>,
    ) -> anyhow::Result<EmulationManifest> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = self.refuses.lock().clone() {
            return Err(refusal.into());
        }
        let given = self.manifest.lock().clone();
        Ok(match given {
            Some(manifest) => EmulationManifest {
                now: now_ms() as f64,
                ..manifest
            },
            None => manifest_of("R", "f", 0),
        })
    }

    async fn download(
        &self,
        _path: &str,
        _dest: &Path,
        _signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn upload_chunk(
        &self,
        _id: &str,
        _offset: u64,
        _total: u64,
        _data: &[u8],
        _signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn commit(
        &self,
        _commit: &EmulationCommit,
        _signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn remove(
        &self,
        _request: &EmulationDelete,
        _signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The hosts by address; any other address refuses the connection.
#[derive(Default)]
struct Clients {
    connections: HashMap<String, Arc<dyn HostConnection>>,
    pairs_with: Option<PairResponse>,
}

#[async_trait]
impl HostClient for Clients {
    async fn probe(&self, _address: &str, _port: u16) -> anyhow::Result<ProbeResult> {
        Err(anyhow::anyhow!("not used"))
    }

    async fn pair(
        &self,
        _address: &str,
        _port: u16,
        _pin: &str,
        _client_id: &str,
        _client_name: &str,
    ) -> anyhow::Result<PairResponse> {
        self.pairs_with
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not used"))
    }

    fn connect(&self, target: ConnectOptions) -> Arc<dyn HostConnection> {
        match self.connections.get(&target.address) {
            Some(connection) => connection.clone(),
            None => Arc::new(Conn {
                info: answers(|()| Err(anyhow::anyhow!("ECONNREFUSED"))),
                ..Default::default()
            }),
        }
    }
}

pub fn clients(connections: Vec<(&str, Conn)>) -> Option<Arc<dyn HostClient>> {
    pairing_clients(connections, None)
}

/// As [`clients`]; a pairing answers with this host.
pub fn pairing_clients(
    connections: Vec<(&str, Conn)>,
    pairs_with: Option<PairResponse>,
) -> Option<Arc<dyn HostClient>> {
    Some(Arc::new(Clients {
        connections: connections
            .into_iter()
            .map(|(address, conn)| {
                let conn: Arc<dyn HostConnection> = Arc::new(conn);
                (address.to_string(), conn)
            })
            .collect(),
        pairs_with,
    }))
}

pub fn pair_response(host_id: &str, host_name: &str) -> PairResponse {
    PairResponse {
        host_id: host_id.to_string(),
        host_name: host_name.to_string(),
        token: "t".repeat(32),
        fingerprint: "cd".repeat(32),
        external_ip: None,
    }
}

/// This PC's way to host-1 at 192.168.1.5.
pub fn to_host(conn: Conn) -> PartialStreamingIo {
    PartialStreamingIo {
        host_client: clients(vec![("192.168.1.5", conn)]),
        ..Default::default()
    }
}

pub fn found(id: &str, address: &str) -> FoundHost {
    FoundHost {
        id: id.to_string(),
        name: if id == "host-1" {
            "Living Room"
        } else {
            "Office"
        }
        .to_string(),
        port: 47900,
        fingerprint: "cd".repeat(32),
        address: address.to_string(),
    }
}

/// A store whose installs run until they are told to end.
#[derive(Default)]
pub struct FakeStore {
    pub ends: Mutex<Vec<CancellationToken>>,
}

impl FakeStore {
    pub fn started(&self) -> usize {
        self.ends.lock().len()
    }

    pub fn end(&self, index: usize) {
        self.ends.lock()[index].cancel();
    }
}

#[async_trait]
impl InstallQueueRunner for FakeStore {
    async fn start(
        &self,
        _entry: InstallQueueEntry,
        _options: InstallQueueStartOptions,
    ) -> anyhow::Result<InstallQueueStart> {
        let end = CancellationToken::new();
        self.ends.lock().push(end.clone());
        Ok(InstallQueueStart {
            done: Some(
                async move {
                    end.cancelled().await;
                    None::<InstallQueueOutcome>
                }
                .boxed(),
            ),
            ..Default::default()
        })
    }

    fn report_error(&self, _entry: &InstallQueueEntry, _message: &str) {}
}

pub fn store_item(game_id: &str) -> InstallQueueItem {
    InstallQueueItem {
        game_id: game_id.to_string(),
        title: game_id.to_string(),
        kind: InstallQueueEntryKind::Store,
        source: InstallQueueEntrySource::Steam,
        from: "Steam".to_string(),
    }
}

pub fn host_rom_item(game_id: &str, title: &str, from: &str) -> InstallQueueItem {
    InstallQueueItem {
        game_id: game_id.to_string(),
        title: title.to_string(),
        kind: InstallQueueEntryKind::HostRom,
        source: InstallQueueEntrySource::Host,
        from: from.to_string(),
    }
}

/// Reads a text file.
#[track_caller]
pub fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    std::fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// Writes a file, with the folders to it.
pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// A path under `root`, written with `/`.
pub fn under(root: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(root.to_path_buf(), |at, part| at.join(part))
}
