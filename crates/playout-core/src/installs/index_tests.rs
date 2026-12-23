// Port of src/main/installs/index.test.ts. Real timers, like the TS tests (short tracker intervals and `until`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    ClientInfo, Game, GameUserPatch, InstallProgress, InstallQueueEntry, InstallResult,
    InstallState, OwnedGame, PlayOutEvent, PlayOutEventName, ScannedGame, SourceId, StoreSourceId,
};
use serde_json::{json, Value};

use super::queue::{create_install_queue, InstallQueue, InstallQueueDeps};
use super::tracker::{
    blind_message, held_timeout_message, stalled_message, unconfirmed_message,
    PartialTrackerTiming, ProbeResult, TrackerScan, TrackerScanOptions,
};
use super::{
    create_install_service, InstallAccounts, InstallDeps, InstallIo, InstallProbe, InstallScan,
    InstallService, ProbeFor, SpawnOptions, STORE_START_VISIBLE_SOURCES,
};
use crate::accounts::types::{
    AccountContext, AccountTokens, AuthWindow, InstallSpec, StoreAccount,
};
use crate::events::EventBus;
use crate::logger::{create_logger, Logger};
use crate::services::library_service::{LibraryService, MergeOwnedOptions, MergeScanOptions};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;

const STEAM: StoreSourceId = StoreSourceId::Steam;
const GOG: StoreSourceId = StoreSourceId::Gog;
const PORTAL2: &str = "steam:620";
const CYBERPUNK: &str = "gog:1207658924";

type SpecFn = Arc<dyn Fn(&Game, &ClientInfo) -> Option<InstallSpec> + Send + Sync>;

struct FakeAccount {
    source: StoreSourceId,
    spec: SpecFn,
}

#[async_trait]
impl StoreAccount for FakeAccount {
    fn source(&self) -> StoreSourceId {
        self.source
    }

    fn store_name(&self) -> String {
        if self.source == GOG {
            "GOG Galaxy".to_string()
        } else {
            "Steam".to_string()
        }
    }

    fn supported(&self) -> bool {
        true
    }

    async fn sign_in(
        &self,
        _win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        Ok(None)
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        Ok(Some(tokens.clone()))
    }

    async fn display_name(
        &self,
        _tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn fetch_owned(
        &self,
        _tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        Ok(Vec::new())
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        (self.spec)(game, client)
    }

    fn install_error(&self, _game: &Game, _client: &ClientInfo) -> Option<String> {
        Some("cannot install".to_string())
    }

    fn confirm_message(&self) -> String {
        format!("Confirm in {}", self.source)
    }
}

fn fake_account(
    source: StoreSourceId,
    spec: impl Fn(&Game, &ClientInfo) -> Option<InstallSpec> + Send + Sync + 'static,
) -> Arc<dyn StoreAccount> {
    Arc::new(FakeAccount {
        source,
        spec: Arc::new(spec),
    })
}

fn steam_account() -> Arc<dyn StoreAccount> {
    fake_account(STEAM, |g, _c| {
        Some(InstallSpec::Uri {
            uri: format!("steam://install/{}", g.external_id),
        })
    })
}

fn gog_account() -> Arc<dyn StoreAccount> {
    fake_account(GOG, |g, c| {
        c.path.as_ref().map(|path| InstallSpec::Exec {
            file: path.clone(),
            args: vec![
                format!("/gameId={}", g.external_id),
                "/command=installGame".to_string(),
            ],
            requires_process: Some("GalaxyClient".to_string()),
            follow_up_uri: Some(format!("goggalaxy://openGameView/{}", g.external_id)),
            follow_up_delay_ms: Some(0),
        })
    })
}

/// The `accounts` map of the TS tests, as the install service's accounts.
struct FakeAccounts {
    accounts: Mutex<HashMap<StoreSourceId, Arc<dyn StoreAccount>>>,
}

impl FakeAccounts {
    fn set(&self, source: StoreSourceId, account: Arc<dyn StoreAccount>) {
        self.accounts.lock().insert(source, account);
    }

    fn of_game(&self, game: &Game) -> anyhow::Result<Arc<dyn StoreAccount>> {
        let source = game
            .source
            .as_store()
            .ok_or_else(|| anyhow::anyhow!("not a store game"))?;
        self.account(source)
    }
}

impl InstallAccounts for FakeAccounts {
    fn account(&self, source: StoreSourceId) -> anyhow::Result<Arc<dyn StoreAccount>> {
        self.accounts
            .lock()
            .get(&source)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown store {source}"))
    }

    fn install_spec(
        &self,
        game: &Game,
        client: &ClientInfo,
    ) -> anyhow::Result<Option<InstallSpec>> {
        Ok(self.of_game(game)?.install_spec(game, client))
    }

    fn install_error(&self, game: &Game, client: &ClientInfo) -> anyhow::Result<String> {
        self.of_game(game)?
            .install_error(game, client)
            .ok_or_else(|| anyhow::anyhow!("no install error"))
    }
}

type Gate = Shared<BoxFuture<'static, ()>>;

/// A promise the test resolves: the gate to wait on, and its `release`.
fn gate() -> (Gate, impl FnOnce()) {
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let gate = async move {
        let _ = released.await;
    }
    .boxed()
    .shared();
    (gate, move || {
        let _ = release.send(());
    })
}

/// The `scan` of the TS tests: confirming scans are recorded, the client detection can be made to wait.
struct FakeScan {
    scans: Mutex<Vec<String>>,
    client: Mutex<ClientInfo>,
    /// When set, the store client detection waits for it (a slow detection during a second Install).
    client_gate: Mutex<Option<Gate>>,
}

#[async_trait]
impl TrackerScan for FakeScan {
    async fn run(&self, ids: &[SourceId], _options: TrackerScanOptions) -> anyhow::Result<()> {
        self.scans
            .lock()
            .extend(ids.iter().map(|id| id.to_string()));
        Ok(())
    }
}

#[async_trait]
impl InstallScan for FakeScan {
    async fn client(&self, _id: SourceId) -> ClientInfo {
        let gate = self.client_gate.lock().clone();
        if let Some(gate) = gate {
            gate.await;
        }
        self.client.lock().clone()
    }
}

/// The `io` of the TS tests (`openExternal` and `spawn` are mocks that record their calls).
struct FakeIo {
    opened: Mutex<Vec<String>>,
    spawned: Mutex<Vec<(String, Vec<String>, SpawnOptions)>>,
    running: AtomicBool,
    /// `mockImplementationOnce`: the next `open_external` waits for this.
    open_gate: Mutex<Option<Gate>>,
    /// "probe" and "open", in the order they happened.
    order: Arc<Mutex<Vec<String>>>,
}

impl FakeIo {
    fn opened(&self) -> Vec<String> {
        self.opened.lock().clone()
    }

    fn open_count(&self) -> usize {
        self.opened.lock().len()
    }

    fn was_opened(&self, uri: &str) -> bool {
        self.opened.lock().iter().any(|opened| opened == uri)
    }

    fn spawn_count(&self) -> usize {
        self.spawned.lock().len()
    }

    /// `mockClear()` of both mocks.
    fn clear(&self) {
        self.opened.lock().clear();
        self.spawned.lock().clear();
    }
}

#[async_trait]
impl InstallIo for FakeIo {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        self.opened.lock().push(uri.to_string());
        self.order.lock().push("open".to_string());
        let gate = self.open_gate.lock().take();
        if let Some(gate) = gate {
            gate.await;
        }
        Ok(())
    }

    async fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> anyhow::Result<()> {
        self.spawned
            .lock()
            .push((file.to_string(), args.to_vec(), options.clone()));
        // The `spawn` event comes a moment after the call (TS: `setTimeout(cb, 0)`).
        tokio::task::yield_now().await;
        Ok(())
    }

    async fn is_process_running(&self, _name: &str) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    async fn sleep(&self, _ms: u64) {}
}

fn scanned(external_id: &str, title: &str) -> Vec<ScannedGame> {
    serde_json::from_value(json!([{
        "source": "steam",
        "externalId": external_id,
        "platformId": "steam",
        "title": title,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{external_id}") },
        "tracking": { "mode": "none" }
    }]))
    .expect("a scanned game")
}

fn owned(external_id: &str, title: &str) -> OwnedGame {
    OwnedGame {
        external_id: external_id.to_string(),
        title: title.to_string(),
        ..Default::default()
    }
}

/// The tracker intervals every test service runs with.
fn base_timing() -> PartialTrackerTiming {
    PartialTrackerTiming {
        state_only_probe_ms: Some(50),
        probe_ms: Some(50),
        scan_ms: Some(50),
        timeout_ms: Some(60_000),
        ..Default::default()
    }
}

/// `{ ...base, ...over }`.
fn merge_timing(base: PartialTrackerTiming, over: PartialTrackerTiming) -> PartialTrackerTiming {
    PartialTrackerTiming {
        probe_ms: over.probe_ms.or(base.probe_ms),
        state_only_probe_ms: over.state_only_probe_ms.or(base.state_only_probe_ms),
        scan_ms: over.scan_ms.or(base.scan_ms),
        timeout_ms: over.timeout_ms.or(base.timeout_ms),
        unconfirmed_ms: over.unconfirmed_ms.or(base.unconfirmed_ms),
        held_timeout_ms: over.held_timeout_ms.or(base.held_timeout_ms),
        emit_min_ms: over.emit_min_ms.or(base.emit_min_ms),
    }
}

/// The options of `start_service`.
#[derive(Default)]
struct StartOptions {
    probe: Option<InstallProbe>,
    timing: PartialTrackerTiming,
    log: Option<Logger>,
}

/// A probe that always answers `result`.
fn constant_probe(result: Option<ProbeResult>) -> InstallProbe {
    Arc::new(move || {
        let result = result.clone();
        async move { result }.boxed()
    })
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// Wait (2 s at most) until `check` holds.
async fn until(check: impl Fn() -> bool) {
    let end = tokio::time::Instant::now() + Duration::from_millis(2000);
    while !check() {
        if tokio::time::Instant::now() > end {
            panic!("timed out waiting");
        }
        sleep(5).await;
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    library: Arc<LibraryService>,
    store: Arc<LibraryStore>,
    sessions: Arc<SessionsStore>,
    events: Arc<Mutex<Vec<InstallProgress>>>,
    bus: Arc<EventBus>,
    io: Arc<FakeIo>,
    accounts: Arc<FakeAccounts>,
    scan: Arc<FakeScan>,
    service: Arc<InstallService>,
    queue: Arc<InstallQueue>,
}

impl Fixture {
    async fn new() -> Fixture {
        let dir = tempfile::Builder::new()
            .prefix("playout-install-svc-")
            .tempdir()
            .expect("a temp dir");
        let events: Arc<Mutex<Vec<InstallProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let bus = Arc::new(EventBus::default());
        {
            let events = events.clone();
            // The listener stays for the bus's life.
            let _ = bus.on(PlayOutEventName::InstallProgress, move |event| {
                if let PlayOutEvent::InstallProgress(progress) = event {
                    events.lock().push(progress.clone());
                }
            });
        }
        let store = Arc::new(LibraryStore::new(dir.path().join("library.json")));
        let sessions = Arc::new(SessionsStore::new(dir.path().join("sessions.json")));
        store.load().await.expect("library");
        sessions.load().await.expect("sessions");
        let library = Arc::new(LibraryService::new(
            store.clone(),
            sessions.clone(),
            bus.clone(),
        ));
        library.merge_owned(
            STEAM,
            &[owned("620", "Portal 2")],
            MergeOwnedOptions::default(),
        );
        library.merge_owned(
            GOG,
            &[owned("1207658924", "Cyberpunk 2077")],
            MergeOwnedOptions::default(),
        );
        library.merge_scan(
            SourceId::Steam,
            &scanned("440", "TF2"),
            MergeScanOptions {
                mark_missing: Some(false),
                ..Default::default()
            },
        );
        let client_path = dir.path().join("GalaxyClient.exe");
        std::fs::write(&client_path, "MZ").expect("the client exe");
        let scan = Arc::new(FakeScan {
            scans: Mutex::new(Vec::new()),
            client: Mutex::new(ClientInfo {
                installed: true,
                path: Some(client_path.to_string_lossy().into_owned()),
                version: None,
            }),
            client_gate: Mutex::new(None),
        });
        let io = Arc::new(FakeIo {
            opened: Mutex::new(Vec::new()),
            spawned: Mutex::new(Vec::new()),
            running: AtomicBool::new(true),
            open_gate: Mutex::new(None),
            order: Arc::new(Mutex::new(Vec::new())),
        });
        let accounts = Arc::new(FakeAccounts {
            accounts: Mutex::new(HashMap::from([
                (STEAM, steam_account()),
                (GOG, gog_account()),
            ])),
        });
        let queue = new_queue(dir.path().join("queue.json"), &bus);
        let service = Arc::new(build_service(
            &library,
            &accounts,
            &scan,
            &bus,
            &queue,
            &io,
            StartOptions::default(),
        ));
        queue.begin().await;
        Fixture {
            dir,
            library,
            store,
            sessions,
            events,
            bus,
            io,
            accounts,
            scan,
            service,
            queue,
        }
    }

    /// `queue.dispose()` and `service.dispose()`: PlayOut closes.
    async fn close(&self) {
        self.queue.dispose().await;
        self.service.dispose();
    }

    /// A fresh queue (read from queue.json) and install service, like a PlayOut start.
    async fn start_service(&mut self, options: StartOptions) {
        self.queue = new_queue(self.dir.path().join("queue.json"), &self.bus);
        self.service = Arc::new(build_service(
            &self.library,
            &self.accounts,
            &self.scan,
            &self.bus,
            &self.queue,
            &self.io,
            options,
        ));
        self.queue.begin().await;
    }

    /// Another install service on the same queue (the one before is disposed first).
    fn replace_service(&mut self, options: StartOptions) {
        self.service.dispose();
        self.service = Arc::new(build_service(
            &self.library,
            &self.accounts,
            &self.scan,
            &self.bus,
            &self.queue,
            &self.io,
            options,
        ));
    }

    /// `afterEach`.
    async fn teardown(self) {
        *self.scan.client_gate.lock() = None;
        self.queue.dispose().await;
        self.service.dispose();
        // The library and sessions stores save a moment after a change (debounced: a temp file renamed into this
        // folder). Their pending saves are written out first, so nothing writes here any more when the folder is
        // removed.
        self.store.flush().await;
        self.sessions.flush().await;
    }

    async fn install(&self, id: &str) -> InstallResult {
        self.service
            .install_game(id)
            .await
            .expect("install_game answers")
    }

    fn events(&self) -> Vec<InstallProgress> {
        self.events.lock().clone()
    }

    fn has_failed_event(&self) -> bool {
        self.events
            .lock()
            .iter()
            .any(|e| e.state == InstallState::Failed)
    }

    fn install_ids(&self) -> Vec<String> {
        self.service
            .get_installs()
            .into_iter()
            .map(|p| p.game_id)
            .collect()
    }

    /// `${gameId}:${state}` of every queue entry.
    fn queue_states(&self) -> Vec<String> {
        self.service
            .get_install_queue()
            .iter()
            .map(|e| format!("{}:{}", e.game_id, e.state))
            .collect()
    }

    fn set_client(&self, client: ClientInfo) {
        *self.scan.client.lock() = client;
    }

    fn client_path(&self) -> String {
        self.scan.client.lock().path.clone().expect("a client path")
    }

    /// Portal 2 shows up installed in a Steam scan.
    fn portal2_installed(&self) {
        self.library.merge_scan(
            SourceId::Steam,
            &scanned("620", "Portal 2"),
            MergeScanOptions {
                mark_missing: Some(false),
                ..Default::default()
            },
        );
    }
}

fn new_queue(state_file: PathBuf, bus: &Arc<EventBus>) -> Arc<InstallQueue> {
    Arc::new(create_install_queue(InstallQueueDeps {
        state_file,
        events: (**bus).clone(),
        log: Logger::silent(),
        now: None,
        settle_wait_ms: None,
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_service(
    library: &Arc<LibraryService>,
    accounts: &Arc<FakeAccounts>,
    scan: &Arc<FakeScan>,
    bus: &Arc<EventBus>,
    queue: &Arc<InstallQueue>,
    io: &Arc<FakeIo>,
    options: StartOptions,
) -> InstallService {
    let probe = options.probe;
    let order = io.order.clone();
    let probe_for: ProbeFor = Arc::new(
        move |_game: Game, _source: StoreSourceId, _client: ClientInfo| {
            order.lock().push("probe".to_string());
            let probe = probe.clone();
            async move { Ok(probe) }.boxed()
        },
    );
    create_install_service(InstallDeps {
        library: library.clone(),
        accounts: accounts.clone(),
        scan: scan.clone(),
        events: bus.clone(),
        log: options.log.unwrap_or_else(Logger::silent),
        queue: queue.clone(),
        io: Some(io.clone()),
        probe_for: Some(probe_for),
        timing: Some(merge_timing(base_timing(), options.timing)),
    })
}

fn ok() -> InstallResult {
    InstallResult {
        ok: true,
        error: None,
        queued: None,
    }
}

fn queued(position: i64) -> InstallResult {
    InstallResult {
        ok: true,
        error: None,
        queued: Some(position),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// InstallService
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn opens_the_allow_listed_uri_and_tracks_the_game() {
    let fx = Fixture::new().await;
    let result = fx.install(PORTAL2).await;
    assert_eq!(result, ok());
    assert!(fx.io.was_opened("steam://install/620"));
    let installs = fx.service.get_installs();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0].game_id, PORTAL2);
    assert_eq!(installs[0].source, STEAM);
    assert_eq!(installs[0].state, InstallState::Starting);
    assert_eq!(installs[0].message.as_deref(), Some("Confirm in steam"));
    assert_eq!(fx.events().len(), 1);
    // A second Install re-sends the URI and keeps the one watch.
    fx.install(PORTAL2).await;
    assert_eq!(fx.io.open_count(), 2);
    assert_eq!(fx.service.get_installs().len(), 1);
    fx.teardown().await;
}

#[tokio::test]
async fn builds_the_progress_reader_before_the_hand_off_so_a_log_tail_is_anchored_at_the_client_output(
) {
    let mut fx = Fixture::new().await;
    fx.replace_service(StartOptions::default());
    fx.io.order.lock().clear();
    assert_eq!(fx.install(PORTAL2).await, ok());
    assert_eq!(*fx.io.order.lock(), vec!["probe", "open"]);
    // A second Install for the tracked game re-sends the URI without a new reader.
    fx.install(PORTAL2).await;
    assert_eq!(*fx.io.order.lock(), vec!["probe", "open", "open"]);
    assert_eq!(fx.service.tracked_game_ids(), vec![PORTAL2.to_string()]);
    fx.teardown().await;
}

#[tokio::test]
async fn refuses_installed_games_non_store_games_and_games_without_an_install_form() {
    let fx = Fixture::new().await;
    let installed = fx.install("steam:440").await;
    assert!(!installed.ok);
    assert!(installed
        .error
        .as_deref()
        .is_some_and(|error| error.contains("already installed")));
    fx.set_client(ClientInfo {
        installed: false,
        path: None,
        version: None,
    });
    assert_eq!(
        fx.install(CYBERPUNK).await,
        InstallResult {
            ok: false,
            error: Some("cannot install".to_string()),
            queued: None,
        }
    );
    let unknown = fx.service.install_game("nope").await;
    assert!(unknown
        .err()
        .is_some_and(|err| err.to_string().contains("Unknown game")));
    assert_eq!(fx.service.get_installs(), Vec::new());
    fx.teardown().await;
}

#[tokio::test]
async fn refuses_a_uri_outside_the_allow_list_before_it_reaches_the_shell() {
    let fx = Fixture::new().await;
    fx.accounts.set(
        STEAM,
        fake_account(STEAM, |_g, _c| {
            Some(InstallSpec::Uri {
                uri: "https://evil.example/x".to_string(),
            })
        }),
    );
    let result = fx.install(PORTAL2).await;
    assert!(!result.ok);
    assert!(result
        .error
        .as_deref()
        .is_some_and(|error| error.contains("Refusing")));
    assert_eq!(fx.io.open_count(), 0);
    fx.teardown().await;
}

#[tokio::test]
async fn runs_the_client_command_when_its_process_is_up_else_only_the_follow_up_uri() {
    let fx = Fixture::new().await;
    assert_eq!(fx.install(CYBERPUNK).await, ok());
    {
        let spawned = fx.io.spawned.lock();
        assert_eq!(spawned.len(), 1);
        let (file, args, options) = &spawned[0];
        assert_eq!(file, &fx.client_path());
        assert_eq!(
            args,
            &vec![
                "/gameId=1207658924".to_string(),
                "/command=installGame".to_string()
            ]
        );
        assert!(options.detached);
    }
    // The follow-up URI is sent a moment after the spawn, not waited for.
    until(|| fx.io.was_opened("goggalaxy://openGameView/1207658924")).await;
    fx.service.cancel_install_tracking(CYBERPUNK);

    fx.io.clear();
    fx.io.running.store(false, Ordering::SeqCst);
    assert_eq!(fx.install(CYBERPUNK).await, ok());
    assert_eq!(fx.io.spawn_count(), 0);
    assert!(fx.io.was_opened("goggalaxy://openGameView/1207658924"));
    fx.teardown().await;
}

/// `vi.spyOn(quiet, 'warn')`: the warnings logged on this thread while it is the default subscriber.
struct WarnCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for WarnCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines.lock().push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test]
async fn warns_when_a_follow_up_uri_outside_the_allow_list_is_dropped_after_the_client_command_ran()
{
    let mut fx = Fixture::new().await;
    fx.accounts.set(
        GOG,
        fake_account(GOG, |g, c| {
            c.path.as_ref().map(|path| InstallSpec::Exec {
                file: path.clone(),
                args: vec![format!("/gameId={}", g.external_id)],
                requires_process: Some("GalaxyClient".to_string()),
                follow_up_uri: Some("https://evil.example/x".to_string()),
                follow_up_delay_ms: Some(0),
            })
        }),
    );
    // A logger that writes (the fixture's is silent), heard by this test alone.
    fx.replace_service(StartOptions {
        log: Some(create_logger("installs")),
        ..Default::default()
    });
    let warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let _capture = tracing::subscriber::set_default(WarnCapture {
            lines: warnings.clone(),
        });
        assert_eq!(fx.install(CYBERPUNK).await, ok());
        assert!(fx.io.spawn_count() > 0);
        sleep(5).await;
        assert_eq!(fx.io.open_count(), 0);
        assert_eq!(
            *warnings.lock(),
            vec![
                "Cyberpunk 2077: follow-up https: URL is not on the install allow-list; not opened"
                    .to_string()
            ]
        );
    }
    fx.teardown().await;
}

#[tokio::test]
async fn releases_the_queue_when_a_held_watch_saw_no_change_for_the_long_last_resort_timeout() {
    let mut fx = Fixture::new().await;
    fx.close().await;
    // No probe: PlayOut cannot see the store, which (say) cancelled the install.
    fx.start_service(StartOptions {
        timing: PartialTrackerTiming {
            unconfirmed_ms: Some(50),
            timeout_ms: Some(100),
            held_timeout_ms: Some(250),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    until(|| fx.io.spawn_count() > 0).await;
    let failed = fx
        .events()
        .into_iter()
        .find(|e| e.game_id == PORTAL2 && e.state == InstallState::Failed)
        .expect("a failed event");
    assert_eq!(failed.message, Some(held_timeout_message("Steam", 250)));
    assert_eq!(fx.queue_states(), vec!["gog:1207658924:active"]);
    // Pressing Install again queues it again.
    assert_eq!(fx.install(PORTAL2).await, queued(1));
    fx.teardown().await;
}

#[tokio::test]
async fn ends_the_watch_with_done_when_the_confirming_scan_finds_the_game_installed() {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    sleep(120).await;
    assert!(fx.scan.scans.lock().iter().any(|id| id == "steam"));
    fx.portal2_installed();
    sleep(120).await;
    let last = fx.events().last().cloned().expect("an event");
    assert_eq!(last.game_id, PORTAL2);
    assert_eq!(last.state, InstallState::Done);
    assert_eq!(fx.service.get_installs(), Vec::new());
    assert_eq!(
        fx.library.get_game(PORTAL2).and_then(|game| game.owned),
        Some(true)
    );
    fx.teardown().await;
}

#[tokio::test]
async fn cancel_install_tracking_drops_the_entry_without_a_final_event() {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    let count = fx.events().len();
    fx.service.cancel_install_tracking(PORTAL2);
    assert_eq!(fx.service.get_installs(), Vec::new());
    sleep(80).await;
    assert_eq!(fx.events().len(), count);
    fx.teardown().await;
}

#[tokio::test]
async fn queues_a_second_game_while_one_installs_and_hands_it_to_its_store_when_the_first_ends() {
    let fx = Fixture::new().await;
    assert_eq!(fx.install(PORTAL2).await, ok());
    assert_eq!(fx.install(CYBERPUNK).await, queued(1));
    assert_eq!(fx.io.spawn_count(), 0);
    let queue = fx.service.get_install_queue();
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].game_id, PORTAL2);
    assert_eq!(queue[0].state.as_str(), "active");
    assert_eq!(queue[0].kind.as_str(), "store");
    assert_eq!(queue[0].from, "Steam");
    assert_eq!(queue[1].game_id, CYBERPUNK);
    assert_eq!(queue[1].state.as_str(), "waiting");
    assert_eq!(queue[1].kind.as_str(), "store");
    assert_eq!(queue[1].from, "GOG Galaxy");
    // The owned import keeps the waiting game's record too.
    let mut tracked = fx.service.tracked_game_ids();
    tracked.sort();
    assert_eq!(tracked, vec![CYBERPUNK.to_string(), PORTAL2.to_string()]);
    // Asking again keeps its place.
    assert_eq!(fx.install(CYBERPUNK).await, queued(1));

    fx.service.remove_from_install_queue(PORTAL2);
    // The watch starts once the store client spawned, a moment after the spawn call.
    until(|| fx.io.spawn_count() > 0 && !fx.service.get_installs().is_empty()).await;
    assert_eq!(fx.install_ids(), vec![CYBERPUNK.to_string()]);
    assert_eq!(fx.queue_states(), vec!["gog:1207658924:active"]);
    fx.teardown().await;
}

#[tokio::test]
async fn moves_on_when_the_watch_of_the_installing_game_ends() {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.portal2_installed();
    until(|| fx.io.spawn_count() > 0).await;
    assert!(fx
        .events()
        .iter()
        .any(|e| e.game_id == PORTAL2 && e.state == InstallState::Done));
    let ids: Vec<String> = fx
        .service
        .get_install_queue()
        .into_iter()
        .map(|e| e.game_id)
        .collect();
    assert_eq!(ids, vec![CYBERPUNK.to_string()]);
    fx.teardown().await;
}

#[tokio::test]
async fn reports_a_queued_game_that_cannot_be_handed_over_in_its_turn() {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.set_client(ClientInfo {
        installed: false,
        path: None,
        version: None,
    });
    fx.service.cancel_install_tracking(PORTAL2);
    until(|| fx.events().iter().any(|e| e.game_id == CYBERPUNK)).await;
    let event = fx
        .events()
        .into_iter()
        .find(|e| e.game_id == CYBERPUNK)
        .expect("an event");
    assert_eq!(event.state, InstallState::Failed);
    assert_eq!(event.message.as_deref(), Some("cannot install"));
    assert_eq!(fx.service.get_install_queue(), Vec::new());
    fx.teardown().await;
}

#[tokio::test]
async fn a_game_removed_and_added_again_during_its_hand_off_keeps_its_new_watch_and_the_next_game_still_waits(
) {
    let fx = Fixture::new().await;
    let (open_gate, release) = gate();
    *fx.io.open_gate.lock() = Some(open_gate);
    let first = {
        let service = fx.service.clone();
        tokio::spawn(async move { service.install_game(PORTAL2).await })
    };
    until(|| fx.io.open_count() == 1).await;
    fx.service.cancel_install_tracking(PORTAL2);
    let second = {
        let service = fx.service.clone();
        tokio::spawn(async move { service.install_game(PORTAL2).await })
    };
    sleep(20).await;
    // The new run waits for the old hand-off to settle: one hand-off at a time.
    assert_eq!(fx.io.open_count(), 1);
    release();
    assert_eq!(first.await.expect("joined").expect("answered"), ok());
    assert_eq!(second.await.expect("joined").expect("answered"), ok());
    assert_eq!(fx.io.open_count(), 2);
    // The old hand-off made no watch; the new one's is kept.
    assert_eq!(fx.install_ids(), vec![PORTAL2.to_string()]);
    assert_eq!(fx.queue_states(), vec!["steam:620:active"]);
    assert_eq!(fx.install(CYBERPUNK).await, queued(1));
    sleep(20).await;
    assert_eq!(fx.io.spawn_count(), 0);
    assert_eq!(fx.install_ids(), vec![PORTAL2.to_string()]);
    fx.teardown().await;
}

#[tokio::test]
async fn queues_a_game_under_the_users_own_title() {
    let fx = Fixture::new().await;
    let patch: GameUserPatch =
        serde_json::from_value(json!({ "user": { "titleOverride": "CP2077" } })).expect("a patch");
    fx.library
        .update_game(CYBERPUNK, patch, None)
        .expect("the game is updated");
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    let titles: Vec<String> = fx
        .service
        .get_install_queue()
        .into_iter()
        .map(|e| e.title)
        .collect();
    assert_eq!(titles, vec!["Portal 2".to_string(), "CP2077".to_string()]);
    fx.teardown().await;
}

#[tokio::test]
async fn resumes_the_watch_of_the_game_installing_when_playout_closed_without_a_new_hand_off() {
    let mut fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.close().await;
    fx.io.clear();

    fx.start_service(StartOptions::default()).await;
    until(|| !fx.service.get_installs().is_empty()).await;
    assert_eq!(fx.io.open_count(), 0);
    let installs = fx.service.get_installs();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0].game_id, PORTAL2);
    assert_eq!(
        installs[0].message.as_deref(),
        Some("Installing through Steam…")
    );
    assert_eq!(
        fx.queue_states(),
        vec!["steam:620:active", "gog:1207658924:waiting"]
    );
    fx.teardown().await;
}

#[tokio::test]
async fn hands_the_game_over_again_when_playout_closed_before_the_store_was_asked() {
    let mut fx = Fixture::new().await;
    // The entry was saved active, but PlayOut quit before the hand-off finished (no handedOff in the file).
    fx.close().await;
    std::fs::write(
        fx.dir.path().join("queue.json"),
        json!({
            "version": 1,
            "entries": [
                {
                    "gameId": "steam:620",
                    "title": "Portal 2",
                    "kind": "store",
                    "source": "steam",
                    "from": "Steam",
                    "state": "active",
                    "addedAt": "2026-01-01T00:00:00.000Z"
                }
            ]
        })
        .to_string(),
    )
    .expect("queue.json");
    fx.start_service(StartOptions::default()).await;
    until(|| fx.io.open_count() > 0).await;
    assert!(fx.io.was_opened("steam://install/620"));
    let installs = fx.service.get_installs();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0].game_id, PORTAL2);
    assert_eq!(installs[0].state, InstallState::Starting);
    // Marked as handed off now, so the next restart only watches.
    fx.queue.dispose().await;
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.dir.path().join("queue.json")).expect("queue.json"),
    )
    .expect("json");
    assert_eq!(saved["entries"][0]["gameId"], json!("steam:620"));
    assert_eq!(saved["entries"][0]["handedOff"], json!(true));
    let first: InstallQueueEntry = fx.service.get_install_queue()[0].clone();
    let public = serde_json::to_value(&first).expect("json");
    assert!(public.get("handedOff").is_none());
    fx.teardown().await;
}

#[tokio::test]
async fn moves_on_when_the_store_never_shows_the_install_with_a_message_to_press_install_again() {
    let mut fx = Fixture::new().await;
    fx.close().await;
    fx.start_service(StartOptions {
        probe: Some(constant_probe(None)),
        timing: PartialTrackerTiming {
            unconfirmed_ms: Some(150),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    until(|| fx.io.spawn_count() > 0).await;
    let failed = fx
        .events()
        .into_iter()
        .find(|e| e.game_id == PORTAL2 && e.state == InstallState::Failed)
        .expect("a failed event");
    assert_eq!(failed.message, Some(unconfirmed_message("Steam")));
    assert_eq!(fx.queue_states(), vec!["gog:1207658924:active"]);
    // Pressing Install again queues it again.
    assert_eq!(fx.install(PORTAL2).await, queued(1));
    fx.teardown().await;
}

#[tokio::test]
async fn keeps_the_queue_while_the_store_shows_the_install_but_it_stalls_paused_there() {
    let mut fx = Fixture::new().await;
    fx.close().await;
    fx.start_service(StartOptions {
        probe: Some(constant_probe(Some(ProbeResult {
            state: Some(InstallState::Downloading),
            percent: Some(30.0),
            fingerprint: "same".to_string(),
            ..Default::default()
        }))),
        timing: PartialTrackerTiming {
            unconfirmed_ms: Some(100),
            timeout_ms: Some(150),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    let stalled = stalled_message("Steam", 150);
    until(|| {
        fx.events()
            .iter()
            .any(|e| e.game_id == PORTAL2 && e.message.as_deref() == Some(stalled.as_str()))
    })
    .await;
    sleep(200).await;
    let installs = fx.service.get_installs();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0].game_id, PORTAL2);
    assert_eq!(installs[0].state, InstallState::Downloading);
    assert_eq!(installs[0].message.as_deref(), Some(stalled.as_str()));
    assert!(!fx.has_failed_event());
    assert_eq!(fx.io.spawn_count(), 0);
    assert_eq!(
        fx.queue_states(),
        vec!["steam:620:active", "gog:1207658924:waiting"]
    );
    // The user takes it out: the next one goes.
    fx.service.remove_from_install_queue(PORTAL2);
    until(|| fx.io.spawn_count() > 0).await;
    fx.teardown().await;
}

#[test]
fn only_ends_a_fresh_unconfirmed_watch_by_a_timer_for_stores_whose_probe_reliably_sees_the_start() {
    let mut sources: Vec<&str> = STORE_START_VISIBLE_SOURCES
        .iter()
        .map(|source| source.as_str())
        .collect();
    sources.sort();
    assert_eq!(sources, vec!["battlenet", "epic", "gog", "steam"]);
}

#[tokio::test]
async fn never_ends_a_resumed_watch_by_a_timer_it_holds_the_queue_and_says_playout_cannot_see_it() {
    let mut fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.close().await;
    fx.events.lock().clear();
    // The store never shows anything PlayOut can see after the restart.
    fx.start_service(StartOptions {
        probe: Some(constant_probe(None)),
        timing: PartialTrackerTiming {
            unconfirmed_ms: Some(50),
            timeout_ms: Some(120),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let blind = blind_message("Steam");
    until(|| {
        fx.events()
            .iter()
            .any(|e| e.message.as_deref() == Some(blind.as_str()))
    })
    .await;
    sleep(150).await;
    assert!(!fx.has_failed_event());
    let installs = fx.service.get_installs();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0].game_id, PORTAL2);
    assert_eq!(installs[0].message.as_deref(), Some(blind.as_str()));
    assert_eq!(fx.io.spawn_count(), 0);
    assert_eq!(
        fx.queue_states(),
        vec!["steam:620:active", "gog:1207658924:waiting"]
    );
    // The confirming scan still ends it.
    fx.portal2_installed();
    until(|| fx.io.spawn_count() > 0).await;
    fx.teardown().await;
}

#[tokio::test]
async fn never_ends_a_fresh_watch_without_a_probe_by_a_timer() {
    let mut fx = Fixture::new().await;
    fx.close().await;
    fx.start_service(StartOptions {
        timing: PartialTrackerTiming {
            unconfirmed_ms: Some(50),
            timeout_ms: Some(120),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    let blind = blind_message("Steam");
    until(|| {
        fx.events()
            .iter()
            .any(|e| e.message.as_deref() == Some(blind.as_str()))
    })
    .await;
    sleep(150).await;
    assert!(!fx.has_failed_event());
    assert_eq!(fx.io.spawn_count(), 0);
    assert_eq!(fx.queue.active_id().as_deref(), Some(PORTAL2));
    fx.teardown().await;
}

#[tokio::test]
async fn a_second_install_whose_game_stopped_installing_meanwhile_queues_it_instead_of_making_its_own_watch(
) {
    let fx = Fixture::new().await;
    assert_eq!(fx.install(PORTAL2).await, ok());
    assert_eq!(fx.install(CYBERPUNK).await, queued(1));
    let (client_gate, release) = gate();
    *fx.scan.client_gate.lock() = Some(client_gate);
    let again = {
        let service = fx.service.clone();
        tokio::spawn(async move { service.install_game(PORTAL2).await })
    };
    sleep(10).await;
    // The user takes the installing game out while the second Install looks up the store client.
    fx.service.remove_from_install_queue(PORTAL2);
    release();
    *fx.scan.client_gate.lock() = None;
    assert_eq!(again.await.expect("joined").expect("answered"), queued(1));
    // The watch starts once the store client spawned, a moment after the spawn call.
    until(|| fx.io.spawn_count() > 0 && !fx.service.get_installs().is_empty()).await;
    // Only the queue's watch (GOG's) runs; Portal 2 waits its turn, unwatched and not handed off again.
    assert_eq!(fx.install_ids(), vec![CYBERPUNK.to_string()]);
    assert_eq!(
        fx.io
            .opened()
            .iter()
            .filter(|uri| uri.starts_with("steam:"))
            .count(),
        1
    );
    assert_eq!(
        fx.queue_states(),
        vec!["gog:1207658924:active", "steam:620:waiting"]
    );
    fx.teardown().await;
}

#[tokio::test]
async fn a_second_install_while_the_game_is_installing_re_sends_the_hand_off_and_makes_no_new_watch(
) {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    let before = fx.service.get_installs();
    assert_eq!(fx.install(PORTAL2).await, ok());
    assert_eq!(fx.io.open_count(), 2);
    assert_eq!(fx.service.get_installs(), before);
    assert_eq!(fx.service.get_install_queue().len(), 1);
    fx.teardown().await;
}

#[tokio::test]
async fn drops_a_waiting_store_game_from_the_queue_as_soon_as_it_shows_up_installed() {
    let fx = Fixture::new().await;
    fx.library.merge_owned(
        STEAM,
        &[owned("620", "Portal 2"), owned("400", "Portal")],
        MergeOwnedOptions::default(),
    );
    fx.install(CYBERPUNK).await;
    fx.install(PORTAL2).await;
    fx.install("steam:400").await;
    let lists: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let lists = lists.clone();
        let _ = fx.bus.on(PlayOutEventName::InstallsQueue, move |event| {
            if let PlayOutEvent::InstallsQueue(list) = event {
                lists
                    .lock()
                    .push(list.iter().map(|e| e.game_id.clone()).collect());
            }
        });
    }
    // Portal 2 was installed straight in Steam.
    fx.portal2_installed();
    assert_eq!(
        fx.queue_states(),
        vec!["gog:1207658924:active", "steam:400:waiting"]
    );
    assert_eq!(
        lists.lock().last().cloned(),
        Some(vec![CYBERPUNK.to_string(), "steam:400".to_string()])
    );
    // The active game is left to its watch.
    assert_eq!(fx.install_ids(), vec![CYBERPUNK.to_string()]);
    fx.teardown().await;
}

// ---------------------------------------------------------------------------------------------------------------
// InstallService: pause and resume
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn pausing_the_installing_game_keeps_its_watch_and_the_queue_and_opens_the_store_downloads_page(
) {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.io.clear();
    fx.service.pause_install(Some(PORTAL2));
    // The page is opened without being waited for: a moment later here.
    until(|| fx.io.was_opened("steam://open/downloads")).await;
    let queue = fx.service.get_install_queue();
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].game_id, PORTAL2);
    assert_eq!(queue[0].state.as_str(), "active");
    assert_eq!(queue[0].paused, Some(true));
    assert_eq!(queue[1].game_id, CYBERPUNK);
    assert_eq!(queue[1].state.as_str(), "waiting");
    // Still watched: the store keeps the download until it is paused there.
    assert_eq!(fx.install_ids(), vec![PORTAL2.to_string()]);
    sleep(30).await;
    assert_eq!(fx.io.spawn_count(), 0);

    fx.service.resume_install(Some(PORTAL2));
    sleep(10).await;
    assert_eq!(fx.io.open_count(), 1);
    assert_eq!(fx.service.get_install_queue()[0].paused, None);
    fx.teardown().await;
}

#[tokio::test]
async fn opens_another_stores_library_page_and_a_waiting_game_is_paused_without_opening_anything() {
    let fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.install(CYBERPUNK).await;
    fx.io.clear();
    fx.service.pause_install(Some(CYBERPUNK));
    sleep(10).await;
    assert_eq!(fx.io.open_count(), 0);
    let queue = fx.service.get_install_queue();
    assert_eq!(queue[1].game_id, CYBERPUNK);
    assert_eq!(queue[1].paused, Some(true));
    // The paused game is skipped when the installing one goes.
    fx.service.remove_from_install_queue(PORTAL2);
    sleep(30).await;
    assert_eq!(fx.io.spawn_count(), 0);
    let queue = fx.service.get_install_queue();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].game_id, CYBERPUNK);
    assert_eq!(queue[0].state.as_str(), "waiting");
    assert_eq!(queue[0].paused, Some(true));
    // Resumed with nothing installing: it is handed over at once, then pausing it opens GOG Galaxy.
    fx.service.resume_install(None);
    until(|| fx.io.spawn_count() > 0 && !fx.service.get_installs().is_empty()).await;
    fx.io.clear();
    fx.service.pause_install(None);
    until(|| fx.io.was_opened("goggalaxy://openGameView")).await;
    let queue = fx.service.get_install_queue();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].game_id, CYBERPUNK);
    assert_eq!(queue[0].state.as_str(), "active");
    assert_eq!(queue[0].paused, Some(true));
    fx.teardown().await;
}

#[tokio::test]
async fn a_paused_installing_game_is_watched_again_after_a_restart_without_opening_the_store_again()
{
    let mut fx = Fixture::new().await;
    fx.install(PORTAL2).await;
    fx.service.pause_install(Some(PORTAL2));
    until(|| fx.io.was_opened("steam://open/downloads")).await;
    fx.close().await;
    fx.io.clear();

    fx.start_service(StartOptions::default()).await;
    until(|| !fx.service.get_installs().is_empty()).await;
    sleep(10).await;
    assert_eq!(fx.io.open_count(), 0);
    let queue = fx.service.get_install_queue();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].game_id, PORTAL2);
    assert_eq!(queue[0].state.as_str(), "active");
    assert_eq!(queue[0].paused, Some(true));
    fx.teardown().await;
}
