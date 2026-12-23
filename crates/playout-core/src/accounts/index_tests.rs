// Port of src/main/accounts/index.test.ts.
//
// PORT-NOTE: vitest's module state (`fake`, `changed`, `enqueued` ...) set up by `beforeEach` is a `Fixture` each
// test builds; the fake store reads its script from a shared `Fake` the test changes as it goes. The import trace
// is a real DiagLog on a temp file (a DiagLog is a struct, not an object of functions), read back without its
// timestamps.
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    AccountStatus, AccountStatusErrorKind, ClientInfo, Game, LibraryChangedPayload,
    LibraryChangedReason, OwnedGame, PlayOutEvent, PlayOutEventName, ScannedGame, SettingsPatch,
    SourceId, StoreSourceId,
};
use serde_json::{json, Value};

use super::auth_window::AuthWindows;
use super::test_helpers::{scripted_window, silent_log, ScriptedPage};
use super::token_store::{TokenCrypto, TokenStore};
use super::types::{
    AccountContext, AccountTokens, AuthPage, AuthValue, AuthWindow, InstallSpec,
    SessionExpiredError, StoreAccount,
};
use super::{
    create_accounts_service, session_expired_message, AccountsDeps, AccountsMetadata,
    AccountsService, AccountsWindow, EpicCredential, SharedError, SteamTokens, RETRY_LATER_MINUTES,
};
use crate::diag_log::create_diag_log;
use crate::events::EventBus;
use crate::host::BrowserWindow;
use crate::scrapers::http::{HttpError, HttpErrorInfo};
use crate::services::library_service::{LibraryService, MergeScanOptions, RemoteMediaImport};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;
use crate::store::settings_store::SettingsStore;

type Gate = Shared<BoxFuture<'static, ()>>;
type MakeError = Arc<dyn Fn() -> anyhow::Error + Send + Sync>;

/// What `refresh` answers: the tokens it was given, or these (`None`: the session is dead).
#[derive(Clone)]
enum RefreshResult {
    Same,
    Tokens(Option<AccountTokens>),
}

struct Fake {
    sign_in_result: Option<AccountTokens>,
    refresh_result: RefreshResult,
    /// When set, `refresh` fails with this instead of returning.
    refresh_error: Option<MakeError>,
    /// When set, `refresh` waits for it first (the sign-out race).
    refresh_gate: Option<Gate>,
    owned: Vec<OwnedGame>,
    fetch_error: Option<MakeError>,
    fetch_calls: usize,
    /// Called at the start of every `fetch_owned`.
    on_fetch: Option<Box<dyn FnOnce(&mut Fake) + Send>>,
    /// `refresh` calls running now, and the most that ever ran at once.
    refresh_active: usize,
    refresh_max_active: usize,
}

fn tokens(value: Value) -> AccountTokens {
    AccountTokens::from_value(&value).expect("tokens")
}

fn owned(value: Value) -> Vec<OwnedGame> {
    serde_json::from_value(value).expect("owned games")
}

fn new_fake() -> Fake {
    Fake {
        sign_in_result: Some(tokens(json!({
            "kind": "web", "steamId64": "1", "accountName": "example_user", "webapiToken": "t"
        }))),
        refresh_result: RefreshResult::Same,
        refresh_error: None,
        refresh_gate: None,
        owned: owned(json!([
            { "externalId": "620", "title": "Portal 2", "coverUrl": "https://cdn/620.jpg" },
            { "externalId": "440", "title": "Team Fortress 2" }
        ])),
        fetch_error: None,
        fetch_calls: 0,
        on_fetch: None,
        refresh_active: 0,
        refresh_max_active: 0,
    }
}

/// A gate and what opens it (`new Promise<void>((r) => (release = r))`).
fn gate() -> (Gate, impl FnOnce()) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let gate: Gate = async move {
        let _ = rx.await;
    }
    .boxed()
    .shared();
    (gate, move || {
        let _ = tx.send(());
    })
}

/// The reversible stand-in for DPAPI of the TS test: the text itself.
struct PlainCrypto;

impl TokenCrypto for PlainCrypto {
    fn is_encryption_available(&self) -> bool {
        true
    }

    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
        Ok(plain_text.as_bytes().to_vec())
    }

    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
        Ok(String::from_utf8(encrypted.to_vec())?)
    }
}

/// Decrements the running-refresh count when the refresh ends (the TS `finally`).
struct ActiveGuard(Arc<Mutex<Fake>>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.lock().refresh_active -= 1;
    }
}

struct FakeStore {
    source: StoreSourceId,
    store_name: &'static str,
    supported: bool,
    reason: Option<&'static str>,
    fake: Arc<Mutex<Fake>>,
}

fn fake_store(fake: &Arc<Mutex<Fake>>) -> FakeStore {
    FakeStore {
        source: StoreSourceId::Steam,
        store_name: "Steam",
        supported: true,
        reason: None,
        fake: fake.clone(),
    }
}

#[async_trait]
impl StoreAccount for FakeStore {
    fn source(&self) -> StoreSourceId {
        self.source
    }

    fn store_name(&self) -> String {
        self.store_name.to_string()
    }

    fn supported(&self) -> bool {
        self.supported
    }

    fn reason(&self) -> Option<String> {
        self.reason.map(str::to_string)
    }

    async fn sign_in(
        &self,
        _win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        Ok(self.fake.lock().sign_in_result.clone())
    }

    async fn refresh(
        &self,
        t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let gate = {
            let mut fake = self.fake.lock();
            fake.refresh_active += 1;
            fake.refresh_max_active = fake.refresh_max_active.max(fake.refresh_active);
            fake.refresh_gate.clone()
        };
        let _active = ActiveGuard(self.fake.clone());
        if let Some(gate) = gate {
            gate.await;
        }
        let fake = self.fake.lock();
        if let Some(error) = &fake.refresh_error {
            return Err(error());
        }
        Ok(match &fake.refresh_result {
            RefreshResult::Same => Some(t.clone()),
            RefreshResult::Tokens(tokens) => tokens.clone(),
        })
    }

    async fn display_name(
        &self,
        t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        Ok(t.str("accountName").map(str::to_string))
    }

    async fn fetch_owned(
        &self,
        _t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let mut fake = self.fake.lock();
        fake.fetch_calls += 1;
        if let Some(on_fetch) = fake.on_fetch.take() {
            on_fetch(&mut fake);
        }
        if let Some(error) = &fake.fetch_error {
            return Err(error());
        }
        Ok(fake.owned.clone())
    }

    fn install_spec(&self, _game: &Game, _client: &ClientInfo) -> Option<InstallSpec> {
        None
    }

    fn confirm_message(&self) -> String {
        "Confirm the install in Steam".to_string()
    }
}

/// `{ run: async () => null }`.
struct NullWindow;

#[async_trait]
impl AuthWindow for NullWindow {
    async fn run_erased(&self, _page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>> {
        Ok(None)
    }
}

struct FakeAuthWindows {
    visible_open: Arc<AtomicBool>,
    hidden_closed: Arc<Mutex<Vec<String>>>,
    hidden_window: Arc<Mutex<Arc<dyn AuthWindow>>>,
}

impl AuthWindows for FakeAuthWindows {
    fn visible(&self, _source: StoreSourceId, _store_name: &str) -> Arc<dyn AuthWindow> {
        Arc::new(NullWindow)
    }

    fn hidden(&self, _source: StoreSourceId) -> Arc<dyn AuthWindow> {
        self.hidden_window.lock().clone()
    }

    fn is_open(&self) -> bool {
        self.visible_open.load(Ordering::SeqCst)
    }

    fn close_all(&self) {}

    fn close_hidden(&self, source: StoreSourceId) {
        self.hidden_closed.lock().push(source.to_string());
    }
}

/// `{ get: () => null, focus: () => {}, isFullscreen: () => false }`.
struct NoWindow;

impl AccountsWindow for NoWindow {
    fn get(&self) -> Option<BrowserWindow> {
        None
    }

    fn focus(&self) {}

    fn is_fullscreen(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
struct Enqueued {
    ids: Vec<String>,
    seeds: Vec<RemoteMediaImport>,
    cover_only: bool,
}

/// `{ enqueue: (ids, options) => enqueued.push({ ids, options }) }`.
#[derive(Default)]
struct FakeMetadata {
    enqueued: Mutex<Vec<Enqueued>>,
}

impl AccountsMetadata for FakeMetadata {
    fn enqueue(&self, game_ids: &[String], seeds: &[RemoteMediaImport], cover_only: bool) {
        self.enqueued.lock().push(Enqueued {
            ids: game_ids.to_vec(),
            seeds: seeds.to_vec(),
            cover_only,
        });
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    library: Arc<LibraryService>,
    service: AccountsService,
    changed: Arc<Mutex<Vec<Vec<AccountStatus>>>>,
    metadata: Arc<FakeMetadata>,
    cleared: Arc<Mutex<Vec<String>>>,
    fake: Arc<Mutex<Fake>>,
    visible_open: Arc<AtomicBool>,
    hidden_closed: Arc<Mutex<Vec<String>>>,
    hidden_window: Arc<Mutex<Arc<dyn AuthWindow>>>,
    library_events: Arc<Mutex<Vec<LibraryChangedPayload>>>,
    settings: Arc<SettingsStore>,
    trace_file: PathBuf,
}

async fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("playout-accounts-")
        .tempdir()
        .expect("temp dir");
    let path = dir.path().to_path_buf();
    let changed: Arc<Mutex<Vec<Vec<AccountStatus>>>> = Arc::default();
    let cleared: Arc<Mutex<Vec<String>>> = Arc::default();
    let hidden_closed: Arc<Mutex<Vec<String>>> = Arc::default();
    let hidden_window: Arc<Mutex<Arc<dyn AuthWindow>>> =
        Arc::new(Mutex::new(Arc::new(NullWindow) as Arc<dyn AuthWindow>));
    let library_events: Arc<Mutex<Vec<LibraryChangedPayload>>> = Arc::default();
    let visible_open = Arc::new(AtomicBool::new(false));
    let fake = Arc::new(Mutex::new(new_fake()));
    let metadata = Arc::new(FakeMetadata::default());

    let events = Arc::new(EventBus::default());
    {
        let changed = changed.clone();
        let _ = events.on(PlayOutEventName::AccountsChanged, move |event| {
            if let PlayOutEvent::AccountsChanged(rows) = event {
                changed.lock().push(rows.clone());
            }
        });
        let library_events = library_events.clone();
        let _ = events.on(PlayOutEventName::LibraryChanged, move |event| {
            if let PlayOutEvent::LibraryChanged(payload) = event {
                library_events.lock().push(payload.clone());
            }
        });
    }
    let store = Arc::new(LibraryStore::new(path.join("library.json")));
    let sessions = Arc::new(SessionsStore::new(path.join("sessions.json")));
    let settings = Arc::new(SettingsStore::new(path.join("settings.json")));
    store.load().await.expect("library");
    sessions.load().await.expect("sessions");
    settings.load().await.expect("settings");
    let library = Arc::new(LibraryService::new(store, sessions, events.clone()));
    let token_store = Arc::new(TokenStore::new(
        path.join("accounts.json"),
        silent_log(),
        Some(Arc::new(PlainCrypto)),
    ));
    let trace_file = path.join("store-import.log");
    let cleared_by = cleared.clone();
    let service = create_accounts_service(AccountsDeps {
        settings: settings.clone(),
        library: library.clone(),
        events,
        metadata: metadata.clone(),
        window: Arc::new(NoWindow),
        log: silent_log(),
        user_data: path.clone(),
        resources_dir: path.clone(),
        token_store: Some(token_store),
        auth_windows: Some(Arc::new(FakeAuthWindows {
            visible_open: visible_open.clone(),
            hidden_closed: hidden_closed.clone(),
            hidden_window: hidden_window.clone(),
        })),
        accounts: Some(vec![
            Arc::new(fake_store(&fake)),
            Arc::new(FakeStore {
                source: StoreSourceId::Ubisoft,
                store_name: "Ubisoft Connect",
                supported: false,
                reason: Some("No sign-in"),
                fake: fake.clone(),
            }),
        ]),
        clear_partition: Some(Arc::new(move |partition: String| {
            cleared_by.lock().push(partition);
            async { Ok(()) }.boxed()
        })),
        tracked_installs: None,
        on_owned_imported: None,
        on_signed_out: None,
        import_trace: Some(Arc::new(create_diag_log(&trace_file))),
    })
    .await
    .expect("the accounts service");
    Fixture {
        dir,
        library,
        service,
        changed,
        metadata,
        cleared,
        fake,
        visible_open,
        hidden_closed,
        hidden_window,
        library_events,
        settings,
        trace_file,
    }
}

impl Fixture {
    /// `afterEach`.
    async fn close(self) {
        self.service.dispose().await;
    }

    async fn steam_row(&self) -> AccountStatus {
        row_of(&self.service, StoreSourceId::Steam).await
    }

    /// The Steam row of the last accounts:changed: the state once an import's save and emit are done.
    fn last_emitted(&self) -> Option<AccountStatus> {
        self.changed
            .lock()
            .last()
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r.source == StoreSourceId::Steam && !r.importing)
            })
            .cloned()
    }

    /// The trace's lines without their timestamps.
    fn trace_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.trace_file)
            .unwrap_or_default()
            .lines()
            .map(|line| line.get(24..).unwrap_or("").to_string())
            .collect()
    }

    /// The game as library.json holds it.
    fn game(&self, id: &str) -> Option<Value> {
        self.library
            .get_game(id)
            .map(|game| serde_json::to_value(game).expect("json"))
    }

    fn owned_flag(&self, id: &str) -> Option<bool> {
        self.game(id).and_then(|game| game["owned"].as_bool())
    }

    async fn accounts_json(&self) -> Value {
        let raw = tokio::fs::read_to_string(self.dir.path().join("accounts.json"))
            .await
            .expect("accounts.json");
        serde_json::from_str(&raw).expect("json")
    }

    fn fetch_calls(&self) -> usize {
        self.fake.lock().fetch_calls
    }

    fn set_fetch_error(&self, error: Option<MakeError>) {
        self.fake.lock().fetch_error = error;
    }
}

async fn row_of(service: &AccountsService, source: StoreSourceId) -> AccountStatus {
    service
        .get_accounts()
        .await
        .into_iter()
        .find(|r| r.source == source)
        .expect("the store's row")
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// `for (let i = 0; i < 10; i++) await new Promise((r) => setTimeout(r, 5))`.
///
/// PORT-NOTE: the TS waited 50 ms for the import a sign-in starts; here the wait also goes on (bounded) while a
/// row still says "importing", so a slow disk does not fail a test.
async fn settle(service: &AccountsService) {
    for _ in 0..10 {
        sleep_ms(5).await;
    }
    for _ in 0..400 {
        if !service.get_accounts().await.iter().any(|r| r.importing) {
            return;
        }
        sleep_ms(5).await;
    }
}

async fn minutes(n: u64) {
    tokio::time::sleep(Duration::from_secs(n * 60)).await;
}

/// `vi.waitFor`: keeps the (paused) clock moving in small steps while it polls.
async fn until<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        sleep_ms(200).await;
        if check().await {
            return;
        }
    }
    panic!("the awaited state never came");
}

fn http_error(
    message: &'static str,
    status: u16,
    status_text: Option<&'static str>,
    url: &'static str,
) -> MakeError {
    Arc::new(move || {
        anyhow::Error::new(HttpError::new(
            message,
            HttpErrorInfo {
                status: status.into(),
                status_text: status_text.map(Into::into),
                url: url.into(),
                ..Default::default()
            },
        ))
    })
}

fn session_expired() -> MakeError {
    Arc::new(|| anyhow::Error::new(SessionExpiredError::new("Steam")))
}

fn sorted_unique(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut ids: Vec<String> = ids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    ids.sort();
    ids
}

const STEAM: StoreSourceId = StoreSourceId::Steam;

// describe('AccountsService')

#[tokio::test]
async fn lists_every_store_with_the_unsupported_reason_and_signed_out_defaults() {
    let fx = fixture().await;
    let rows = fx.service.get_accounts().await;
    let steam = rows.iter().find(|r| r.source == STEAM).expect("steam");
    assert_eq!(
        serde_json::to_value(steam).expect("json"),
        json!({ "source": "steam", "supported": true, "signedIn": false, "importing": false })
    );
    let ubisoft = rows
        .iter()
        .find(|r| r.source == StoreSourceId::Ubisoft)
        .expect("ubisoft");
    assert!(!ubisoft.supported);
    assert_eq!(ubisoft.reason.as_deref(), Some("No sign-in"));
    assert!(!ubisoft.signed_in);
    fx.close().await;
}

#[tokio::test]
async fn signs_in_stores_the_credential_imports_the_owned_list_and_emits_accounts_changed() {
    let fx = fixture().await;
    let status = fx.service.sign_in(STEAM).await.expect("sign in");
    assert_eq!(status.source, STEAM);
    assert!(status.signed_in);
    assert_eq!(status.display_name.as_deref(), Some("example_user"));
    settle(&fx.service).await;
    let after = fx.steam_row().await;
    assert_eq!(after.last_import_count, Some(2));
    assert!(after
        .last_import_at
        .as_deref()
        .is_some_and(|at| !at.is_empty()));
    assert!(!after.importing);
    let portal = fx.game("steam:620").expect("Portal 2");
    assert_eq!(portal["installed"], json!(false));
    assert_eq!(portal["owned"], json!(true));
    assert_eq!(
        portal["launch"],
        json!({ "kind": "uri", "uri": "steam://install/620" })
    );
    assert!(fx.library.platforms().iter().any(|p| p.id == "steam"));
    assert_eq!(
        sorted_unique(
            fx.metadata
                .enqueued
                .lock()
                .iter()
                .flat_map(|e| e.ids.clone())
        ),
        vec!["steam:440".to_string(), "steam:620".to_string()]
    );
    assert!(fx.changed.lock().len() >= 3);
    assert!(fx.last_emitted().is_some());
    assert_eq!(
        fx.accounts_json().await["accounts"]["steam"]["displayName"],
        json!("example_user")
    );
    fx.close().await;
}

#[tokio::test]
async fn leaves_the_status_unchanged_when_the_window_closes_without_a_credential() {
    let fx = fixture().await;
    fx.fake.lock().sign_in_result = None;
    assert!(!fx.service.sign_in(STEAM).await.expect("sign in").signed_in);
    assert_eq!(fx.fetch_calls(), 0);
    fx.close().await;
}

#[tokio::test]
async fn rejects_a_second_sign_in_while_a_window_is_open_and_unsupported_stores() {
    let fx = fixture().await;
    fx.visible_open.store(true, Ordering::SeqCst);
    let err = fx
        .service
        .sign_in(STEAM)
        .await
        .expect_err("a window is open");
    assert!(
        err.to_string().contains("A sign-in window is already open"),
        "{err}"
    );
    let err = fx
        .service
        .sign_in(StoreSourceId::Ubisoft)
        .await
        .expect_err("unsupported");
    assert!(err.to_string().contains("No sign-in"), "{err}");
    fx.close().await;
}

#[tokio::test]
async fn signs_out_tokens_gone_partition_cleared_owned_only_games_removed() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    let scanned: Vec<ScannedGame> = serde_json::from_value(json!([{
        "source": "steam",
        "externalId": "440",
        "platformId": "steam",
        "title": "TF2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/440" },
        "tracking": { "mode": "none" }
    }]))
    .expect("a scanned game");
    fx.library.merge_scan(
        SourceId::Steam,
        &scanned,
        MergeScanOptions {
            mark_missing: Some(false),
            ..Default::default()
        },
    );
    let status = fx.service.sign_out(STEAM).await.expect("sign out");
    assert!(!status.signed_in);
    assert_eq!(
        *fx.cleared.lock(),
        vec!["persist:account-steam".to_string()]
    );
    assert!(fx.game("steam:620").is_none());
    let tf2 = fx.game("steam:440").expect("TF2");
    assert_eq!(tf2["installed"], json!(true));
    assert_eq!(tf2["owned"], json!(false));
    assert_eq!(status.last_import_at, None);
    fx.close().await;
}

#[tokio::test]
async fn marks_the_session_expired_when_the_refresh_fails_or_the_api_answers_401_twice() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.fake.lock().refresh_result = RefreshResult::Tokens(None);
    let result = fx.service.import_owned(&[STEAM]).await.expect("import");
    assert_eq!(result.sources[0].id, STEAM);
    assert_eq!(
        result.sources[0].error.as_deref(),
        Some(session_expired_message().as_str())
    );
    let row = fx.steam_row().await;
    assert!(!row.signed_in);
    assert_eq!(
        row.error.as_deref(),
        Some(session_expired_message().as_str())
    );
    // The games stay (the account may come back); nothing is removed by a failed import.
    assert_eq!(fx.owned_flag("steam:620"), Some(true));

    fx.fake.lock().refresh_result = RefreshResult::Same;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.set_fetch_error(Some(session_expired()));
    let calls = fx.fetch_calls();
    let again = fx.service.import_owned(&[STEAM]).await.expect("import");
    assert_eq!(
        again.sources[0].error.as_deref(),
        Some(session_expired_message().as_str())
    );
    assert_eq!(fx.fetch_calls(), calls + 2);
    fx.close().await;
}

#[tokio::test]
async fn shares_the_second_refresh_after_a_401_with_a_refresh_started_meanwhile_rotating_refresh_tokens(
) {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.fake.lock().refresh_max_active = 0;
    // The owned fetch answers 401 once; the refresh that follows it is slow.
    let (gate, release) = gate();
    {
        let mut fake = fx.fake.lock();
        fake.fetch_error = Some(session_expired());
        fake.on_fetch = Some(Box::new(move |fake: &mut Fake| {
            fake.refresh_gate = Some(gate);
        }));
    }
    let service = fx.service.clone();
    let pending = tokio::spawn(async move { service.import_owned(&[STEAM]).await });
    for _ in 0..200 {
        if fx.fake.lock().refresh_active != 0 && fx.fake.lock().refresh_gate.is_some() {
            break;
        }
        sleep_ms(5).await;
    }
    assert_eq!(fx.fake.lock().refresh_active, 1);
    // Another reader of the credential asks for a refresh while that one runs: it must join it.
    let service = fx.service.clone();
    let credential = tokio::spawn(async move { service.steam_credential(Some(true)).await });
    for _ in 0..10 {
        sleep_ms(5).await;
    }
    assert_eq!(fx.fake.lock().refresh_active, 1);
    {
        let mut fake = fx.fake.lock();
        fake.fetch_error = None;
        fake.refresh_gate = None;
    }
    release();
    let result = pending.await.expect("the import task").expect("import");
    assert_eq!(result.sources[0].id, STEAM);
    assert_eq!(result.sources[0].imported, 2);
    assert_eq!(result.sources[0].error, None);
    assert!(matches!(
        credential.await.expect("the credential task"),
        Some(SteamTokens::Web(_))
    ));
    assert_eq!(fx.fake.lock().refresh_max_active, 1);
    fx.close().await;
}

#[tokio::test]
async fn sign_out_sticks_while_an_import_of_that_store_is_in_flight() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    // The import's refresh is slow (a hidden-window re-mint); the user signs out meanwhile.
    let (gate, release) = gate();
    fx.fake.lock().refresh_gate = Some(gate);
    let service = fx.service.clone();
    let pending = tokio::spawn(async move { service.import_owned(&[STEAM]).await });
    // PORT-NOTE: the TS waited 5 ms; here until the refresh runs (the same point, not tied to the disk's speed).
    for _ in 0..200 {
        if fx.fake.lock().refresh_active != 0 {
            break;
        }
        sleep_ms(5).await;
    }
    let service = fx.service.clone();
    let sign_out = tokio::spawn(async move { service.sign_out(STEAM).await });
    for _ in 0..200 {
        if !fx.hidden_closed.lock().is_empty() {
            break;
        }
        sleep_ms(5).await;
    }
    assert_eq!(*fx.hidden_closed.lock(), vec!["steam".to_string()]);
    release();
    sign_out
        .await
        .expect("the sign-out task")
        .expect("sign out");
    let result = pending.await.expect("the import task").expect("import");
    assert_eq!(result.sources[0].id, STEAM);
    assert_eq!(result.sources[0].imported, 0);
    settle(&fx.service).await;
    let row = fx.steam_row().await;
    assert!(!row.signed_in);
    assert_eq!(row.last_import_count, None);
    assert!(fx.game("steam:620").is_none());
    assert!(fx.accounts_json().await["accounts"].get("steam").is_none());
    fx.close().await;
}

#[tokio::test]
async fn keeps_the_credential_and_the_games_when_the_refresh_could_not_reach_the_store() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.fake.lock().refresh_error = Some(Arc::new(|| anyhow::anyhow!("fetch failed")));
    let result = fx.service.import_owned(&[STEAM]).await.expect("import");
    let error = result.sources[0].error.clone().unwrap_or_default();
    assert!(error.contains("Could not reach Steam"), "{error}");
    let row = fx.steam_row().await;
    assert!(row.signed_in);
    assert_eq!(row.display_name.as_deref(), Some("example_user"));
    assert_eq!(row.last_import_count, Some(2));
    assert!(row
        .error
        .as_deref()
        .is_some_and(|e| e.contains("Could not reach Steam")));
    assert_eq!(fx.owned_flag("steam:620"), Some(true));
    // The next import, with the store back, clears the error.
    fx.fake.lock().refresh_error = None;
    fx.service.import_owned(&[STEAM]).await.expect("import");
    assert_eq!(fx.steam_row().await.error, None);
    fx.close().await;
}

// PORT-NOTE: vitest faked setTimeout from the middle of these tests; tokio's clock is paused for the whole test
// (`start_paused`), which covers the retry timer and the stores' debounced saves alike.

#[tokio::test(start_paused = true)]
async fn tells_the_user_a_5xx_is_on_the_store_s_side_keeps_the_games_and_retries_in_10_then_30_minutes(
) {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.set_fetch_error(Some(http_error(
        "HTTP 502 Bad Gateway for https://api.steampowered.com/x?key=***",
        502,
        Some("Bad Gateway"),
        "https://api.steampowered.com/x?key=K",
    )));
    let result = fx.service.import_owned(&[STEAM]).await.expect("import");
    let expected = "Steam's servers are not responding right now (HTTP 502 Bad Gateway). This is a problem on Steam's side, not in PlayOut. Your Steam games are unchanged; PlayOut will try again in 10 minutes.";
    assert_eq!(result.sources[0].error.as_deref(), Some(expected));
    let row = fx.steam_row().await;
    assert!(row.signed_in);
    assert_eq!(row.error.as_deref(), Some(expected));
    assert_eq!(row.error_kind, Some(AccountStatusErrorKind::Store));
    assert_eq!(fx.owned_flag("steam:620"), Some(true));
    let trace = fx.trace_lines();
    assert!(trace
        .iter()
        .any(|l| l.starts_with("steam: outcome store unavailable (server HTTP 502)")));
    // The outcome line keeps host + path only: no query string (steamid, key) in the shared trace.
    let outcome = trace
        .iter()
        .find(|l| l.contains("outcome store unavailable"))
        .expect("the outcome line");
    assert!(
        outcome.ends_with("for https://api.steampowered.com/x"),
        "{outcome}"
    );
    assert!(!outcome.contains('?'));

    // A second failing import (Import click) restarts the 10 minutes without stacking a second timer.
    fx.service.import_owned(&[STEAM]).await.expect("import");
    let calls = fx.fetch_calls();
    minutes(9).await;
    assert_eq!(fx.fetch_calls(), calls);
    minutes(u64::from(RETRY_LATER_MINUTES[0]) - 9).await;
    // Finished = its outcome is in the trace and the last accounts:changed (sent after the save) has the notice.
    until(|| async {
        fx.last_emitted()
            .and_then(|r| r.error)
            .is_some_and(|e| e.contains("in 30 minutes"))
    })
    .await;
    assert_eq!(fx.fetch_calls(), calls + 1);

    // The 30-minute retry fails as well: no third one.
    minutes(u64::from(RETRY_LATER_MINUTES[1])).await;
    until(|| async {
        fx.last_emitted()
            .and_then(|r| r.error)
            .is_some_and(|e| e.contains("Import again later"))
    })
    .await;
    assert_eq!(fx.fetch_calls(), calls + 2);
    minutes(120).await;
    assert_eq!(fx.fetch_calls(), calls + 2);

    // A later normal import that fails starts over; the store coming back clears the notice and the timer.
    fx.set_fetch_error(Some(http_error("HTTP 503", 503, None, "u")));
    fx.service.import_owned(&[STEAM]).await.expect("import");
    let error = fx.steam_row().await.error.unwrap_or_default();
    let unavailable = error.find("Service Unavailable");
    let retry = error.find("try again in 10 minutes");
    assert!(
        matches!((unavailable, retry), (Some(a), Some(b)) if a < b),
        "{error}"
    );
    fx.set_fetch_error(None);
    fx.service.import_owned(&[STEAM]).await.expect("import");
    let row = fx.steam_row().await;
    assert_eq!(row.error, None);
    assert_eq!(row.error_kind, None);
    let trace = fx.trace_lines();
    assert!(
        trace
            .last()
            .is_some_and(|l| l.starts_with("steam: outcome imported 2 game(s)")),
        "{:?}",
        trace.last()
    );
    let after = fx.fetch_calls();
    minutes(60).await;
    assert_eq!(fx.fetch_calls(), after);
    fx.close().await;
}

#[tokio::test(start_paused = true)]
async fn cancels_the_automatic_retry_on_sign_out_and_on_dispose() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.set_fetch_error(Some(http_error("HTTP 429", 429, None, "u")));
    let result = fx.service.import_owned(&[STEAM]).await.expect("import");
    let error = result.sources[0].error.clone().unwrap_or_default();
    assert!(
        error.starts_with("Steam is limiting requests right now (HTTP 429 Too Many Requests)"),
        "{error}"
    );
    fx.service.sign_out(STEAM).await.expect("sign out");
    let calls = fx.fetch_calls();
    minutes(60).await;
    assert_eq!(fx.fetch_calls(), calls);

    fx.service.sign_in(STEAM).await.expect("sign in");
    until(|| async { fx.steam_row().await.error_kind == Some(AccountStatusErrorKind::Store) })
        .await;
    let before = fx.fetch_calls();
    fx.service.dispose().await;
    minutes(60).await;
    assert_eq!(fx.fetch_calls(), before);
    fx.close().await;
}

#[tokio::test(start_paused = true)]
async fn keeps_import_failed_for_play_out_side_errors_and_schedules_no_retry() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.set_fetch_error(Some(http_error(
        "invalid JSON from https://api.steampowered.com/x",
        200,
        None,
        "u",
    )));
    fx.service.import_owned(&[STEAM]).await.expect("import");
    let row = fx.steam_row().await;
    assert_eq!(
        row.error.as_deref(),
        Some("Import failed: invalid JSON from https://api.steampowered.com/x")
    );
    assert_eq!(row.error_kind, None);
    let calls = fx.fetch_calls();
    minutes(60).await;
    assert_eq!(fx.fetch_calls(), calls);
    // A 401 is still an expired session.
    {
        let mut fake = fx.fake.lock();
        fake.fetch_error = Some(session_expired());
        fake.refresh_result = RefreshResult::Tokens(None);
    }
    let again = fx.service.import_owned(&[STEAM]).await.expect("import");
    assert_eq!(
        again.sources[0].error.as_deref(),
        Some(session_expired_message().as_str())
    );
    fx.close().await;
}

#[tokio::test]
async fn reports_the_api_key_credential_as_set_in_settings_and_refuses_to_sign_it_out() {
    let fx = fixture().await;
    let patch: SettingsPatch = serde_json::from_value(json!({
        "scrapers": { "steam": { "apiKey": "K", "steamId64": "76561198000000101" } }
    }))
    .expect("a settings patch");
    fx.settings.update(patch);
    let row = fx.steam_row().await;
    assert!(row.signed_in);
    assert_eq!(row.via_settings, Some(true));
    assert!(row
        .display_name
        .as_deref()
        .is_some_and(|name| name.contains("(API key)")));
    let err = fx.service.sign_out(STEAM).await.expect_err("the API key");
    assert!(err.to_string().contains("Settings > Metadata"), "{err}");
    // A web sign-in on top of the key: signing out removes the web credential, the key keeps the games.
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    assert_eq!(fx.owned_flag("steam:620"), Some(true));
    let after = fx.service.sign_out(STEAM).await.expect("sign out");
    assert!(after.signed_in);
    assert_eq!(after.via_settings, Some(true));
    assert_eq!(fx.owned_flag("steam:620"), Some(true));
    fx.close().await;
}

#[tokio::test]
async fn hands_the_store_art_to_the_metadata_service_as_cover_lane_seeds_in_one_enqueue() {
    let fx = fixture().await;
    fx.fake.lock().owned = owned(json!([
        { "externalId": "1", "title": "A", "coverUrl": "https://cdn/1c.jpg", "heroUrl": "https://cdn/1h.jpg" },
        { "externalId": "2", "title": "B", "coverUrl": "https://cdn/2c.jpg", "heroUrl": "https://cdn/2h.jpg" },
        { "externalId": "3", "title": "C", "coverUrl": "https://cdn/3c.jpg", "heroUrl": "https://cdn/3h.jpg" }
    ]));
    fx.settings.mutate(|s| {
        s.scrapers.auto_scrape = false;
    });
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    // The service downloads nothing itself (ARCHITECTURE.md §4.8): one enqueue carries the new games and the
    // store URLs as seeds, covers only because auto-scrape is off.
    assert_eq!(
        fx.library_events
            .lock()
            .iter()
            .filter(|e| e.reason == LibraryChangedReason::Metadata)
            .count(),
        0
    );
    let enqueued = fx.metadata.enqueued.lock().clone();
    assert_eq!(enqueued.len(), 1);
    assert_eq!(
        sorted_unique(enqueued[0].ids.clone()),
        vec![
            "steam:1".to_string(),
            "steam:2".to_string(),
            "steam:3".to_string()
        ]
    );
    assert!(enqueued[0].cover_only);
    let seeds: Vec<Value> = enqueued[0]
        .seeds
        .iter()
        .map(|seed| serde_json::to_value(seed).expect("json"))
        .collect();
    assert_eq!(
        seeds
            .iter()
            .map(|s| format!(
                "{}:{}",
                s["gameId"].as_str().unwrap_or_default(),
                s["kind"].as_str().unwrap_or_default()
            ))
            .collect::<Vec<_>>(),
        vec![
            "steam:1:cover",
            "steam:1:hero",
            "steam:2:cover",
            "steam:2:hero",
            "steam:3:cover",
            "steam:3:hero"
        ]
    );
    assert_eq!(seeds[0]["url"], json!("https://cdn/1c.jpg"));
    fx.close().await;
}

#[tokio::test]
async fn coalesces_concurrent_imports_and_skips_signed_out_sources_when_none_are_named() {
    let fx = fixture().await;
    let none: Option<Vec<StoreSourceId>> = None;
    assert!(fx
        .service
        .import_owned(none.clone())
        .await
        .expect("import")
        .sources
        .is_empty());
    fx.service.sign_in(STEAM).await.expect("sign in");
    settle(&fx.service).await;
    fx.fake.lock().fetch_calls = 0;
    let (a, b) = tokio::join!(
        fx.service.import_owned(&[STEAM]),
        fx.service.import_owned(&[STEAM])
    );
    let (a, b) = (a.expect("import"), b.expect("import"));
    assert_eq!(fx.fetch_calls(), 1);
    assert_eq!(a.sources[0], b.sources[0]);
    assert_eq!(a.sources[0].imported, 2);
    assert_eq!(a.sources[0].added, 0);
    assert_eq!(a.sources[0].removed, 0);
    fx.fake.lock().owned.truncate(1);
    let last = fx.service.import_owned(none).await.expect("import");
    assert_eq!(last.sources[0].imported, 1);
    assert_eq!(last.sources[0].removed, 1);
    assert!(fx.game("steam:440").is_none());
    fx.close().await;
}

// describe('steamOwnedApps')

#[tokio::test]
async fn reads_the_owned_apps_through_the_hidden_steam_window_once_signed_in() {
    let fx = fixture().await;
    assert_eq!(fx.service.steam_owned_apps().await, None);
    fx.service.sign_in(STEAM).await.expect("sign in");
    // The hidden window did not answer: ownership unknown.
    assert_eq!(fx.service.steam_owned_apps().await, None);
    *fx.hidden_window.lock() = Arc::new(scripted_window(vec![ScriptedPage {
        url: "https://store.steampowered.com/dynamicstore/userdata/".to_string(),
        js: Some(json!("{\"rgOwnedApps\":[620,337840],\"rgWishlist\":[]}")),
        ..ScriptedPage::default()
    }]));
    assert_eq!(
        fx.service.steam_owned_apps().await,
        Some(HashSet::from([620, 337840]))
    );
    settle(&fx.service).await;
    fx.close().await;
}

#[tokio::test]
async fn is_null_for_a_page_that_is_not_json_the_store_session_is_gone() {
    let fx = fixture().await;
    fx.service.sign_in(STEAM).await.expect("sign in");
    *fx.hidden_window.lock() = Arc::new(scripted_window(vec![ScriptedPage {
        url: "https://store.steampowered.com/login/".to_string(),
        js: Some(json!("<html>Sign in</html>")),
        ..ScriptedPage::default()
    }]));
    assert_eq!(fx.service.steam_owned_apps().await, None);
    settle(&fx.service).await;
    fx.close().await;
}

// describe('epicCredential')

type RefreshImpl = Arc<
    dyn Fn(AccountTokens) -> BoxFuture<'static, anyhow::Result<Option<AccountTokens>>>
        + Send
        + Sync,
>;

struct EpicFake {
    refresh_calls: Mutex<Vec<AccountTokens>>,
    refresh_active: AtomicUsize,
    refresh_max: AtomicUsize,
    refresh_impl: Mutex<RefreshImpl>,
}

/// Decrements the running-refresh count when the refresh ends (the TS `finally`).
struct EpicActive(Arc<EpicFake>);

impl Drop for EpicActive {
    fn drop(&mut self) {
        self.0.refresh_active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct EpicStore {
    state: Arc<EpicFake>,
}

#[async_trait]
impl StoreAccount for EpicStore {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Epic
    }

    fn store_name(&self) -> String {
        "Epic Games".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    async fn sign_in(
        &self,
        _win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let expires_at = (chrono::Utc::now() + chrono::Duration::milliseconds(3_600_000))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Ok(Some(tokens(json!({
            "kind": "oauth",
            "accountId": "test-account",
            "accessToken": "test-access-1",
            "refreshToken": "test-refresh-1",
            "expiresAt": expires_at
        }))))
    }

    async fn refresh(
        &self,
        t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        self.state.refresh_calls.lock().push(t.clone());
        let active = self.state.refresh_active.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.refresh_max.fetch_max(active, Ordering::SeqCst);
        let _active = EpicActive(self.state.clone());
        let refresh = self.state.refresh_impl.lock().clone();
        refresh(t.clone()).await
    }

    async fn display_name(
        &self,
        t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        Ok(t.str("accountName").map(str::to_string))
    }

    async fn fetch_owned(
        &self,
        _t: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        Ok(Vec::new())
    }

    fn install_spec(&self, _game: &Game, _client: &ClientInfo) -> Option<InstallSpec> {
        None
    }

    fn confirm_message(&self) -> String {
        "Confirm the install in Steam".to_string()
    }
}

struct EpicFixture {
    fx: Fixture,
    epic: AccountsService,
    state: Arc<EpicFake>,
    /// Storing a refreshed credential takes this long (ms).
    store_delay: Arc<AtomicUsize>,
}

async fn epic_fixture() -> EpicFixture {
    let fx = fixture().await;
    let path = fx.dir.path().to_path_buf();
    let same: RefreshImpl = Arc::new(|t: AccountTokens| async move { Ok(Some(t)) }.boxed());
    let state = Arc::new(EpicFake {
        refresh_calls: Mutex::new(Vec::new()),
        refresh_active: AtomicUsize::new(0),
        refresh_max: AtomicUsize::new(0),
        refresh_impl: Mutex::new(same),
    });
    let store_delay = Arc::new(AtomicUsize::new(0));
    // A token store whose writes can be slow (the read-then-refresh race). PORT-NOTE: the TS subclassed TokenStore
    // and overrode `set`; the store's `on_before_set` hook is that seam here.
    let token_store = Arc::new(TokenStore::new(
        path.join("epic-accounts.json"),
        silent_log(),
        Some(Arc::new(PlainCrypto)),
    ));
    {
        let store_delay = store_delay.clone();
        token_store.on_before_set(Some(Arc::new(move || {
            let delay = store_delay.load(Ordering::SeqCst) as u64;
            async move {
                if delay != 0 {
                    sleep_ms(delay).await;
                }
            }
            .boxed()
        })));
    }
    let hidden_window = fx.hidden_window.clone();
    let epic = create_accounts_service(AccountsDeps {
        settings: fx.settings.clone(),
        library: fx.library.clone(),
        events: Arc::new(EventBus::default()),
        metadata: Arc::new(FakeMetadata::default()),
        window: Arc::new(NoWindow),
        log: silent_log(),
        user_data: path.clone(),
        resources_dir: path,
        token_store: Some(token_store),
        auth_windows: Some(Arc::new(FakeAuthWindows {
            visible_open: Arc::new(AtomicBool::new(false)),
            hidden_closed: Arc::default(),
            hidden_window,
        })),
        accounts: Some(vec![Arc::new(EpicStore {
            state: state.clone(),
        })]),
        clear_partition: Some(Arc::new(|_partition: String| async { Ok(()) }.boxed())),
        tracked_installs: None,
        on_owned_imported: None,
        on_signed_out: None,
        import_trace: None,
    })
    .await
    .expect("the accounts service");
    epic.sign_in(StoreSourceId::Epic).await.expect("sign in");
    settle(&epic).await;
    state.refresh_calls.lock().clear();
    EpicFixture {
        fx,
        epic,
        state,
        store_delay,
    }
}

impl EpicFixture {
    fn set_refresh(&self, refresh: RefreshImpl) {
        *self.state.refresh_impl.lock() = refresh;
    }

    async fn close(self) {
        self.epic.dispose().await;
        self.fx.close().await;
    }
}

#[tokio::test]
async fn throws_still_signed_in_when_the_refresh_could_not_reach_epic_install_sizes_just_get_no_token(
) {
    let e = epic_fixture().await;
    e.set_refresh(Arc::new(|_t: AccountTokens| {
        async { Err(anyhow::anyhow!("fetch failed")) }.boxed()
    }));
    let err = e
        .epic
        .epic_credential(Some(true))
        .await
        .expect_err("Epic out of reach");
    assert!(format!("{err:#}").contains("fetch failed"), "{err:#}");
    assert_eq!(e.epic.epic_access_token(Some(true)).await, None);
    assert!(e.epic.epic_signed_in());
    assert!(row_of(&e.epic, StoreSourceId::Epic).await.signed_in);
    e.close().await;
}

#[tokio::test]
async fn is_null_and_signed_out_when_epic_ended_the_session() {
    let e = epic_fixture().await;
    e.set_refresh(Arc::new(|_t: AccountTokens| async { Ok(None) }.boxed()));
    assert_eq!(
        e.epic.epic_credential(Some(true)).await.expect("a read"),
        None
    );
    assert!(!e.epic.epic_signed_in());
    e.close().await;
}

#[tokio::test]
async fn a_forced_refresh_waits_for_a_read_in_flight_and_starts_from_the_token_it_stored() {
    let e = epic_fixture().await;
    let (gate, release) = gate();
    e.set_refresh(Arc::new(move |t: AccountTokens| {
        let gate = gate.clone();
        async move {
            if t.str("refreshToken") == Some("test-refresh-1") {
                gate.await;
                return Ok(Some(
                    t.with("accessToken", "test-access-2")
                        .with("refreshToken", "test-refresh-2"),
                ));
            }
            Ok(Some(
                t.with("accessToken", "test-access-3")
                    .with("refreshToken", "test-refresh-3"),
            ))
        }
        .boxed()
    }));
    e.store_delay.store(30, Ordering::SeqCst);
    let epic = e.epic.clone();
    let plain = tokio::spawn(async move { epic.epic_credential(Some(false)).await });
    for _ in 0..10 {
        sleep_ms(5).await;
    }
    let epic = e.epic.clone();
    let forced = tokio::spawn(async move { epic.epic_credential(Some(true)).await });
    for _ in 0..10 {
        sleep_ms(5).await;
    }
    assert_eq!(e.state.refresh_calls.lock().len(), 1);
    release();
    assert_eq!(
        plain.await.expect("the read task").expect("a read"),
        Some(EpicCredential {
            account_id: "test-account".to_string(),
            access_token: "test-access-2".to_string(),
        })
    );
    assert_eq!(
        forced.await.expect("the read task").expect("a read"),
        Some(EpicCredential {
            account_id: "test-account".to_string(),
            access_token: "test-access-3".to_string(),
        })
    );
    assert_eq!(
        e.state
            .refresh_calls
            .lock()
            .iter()
            .map(|t| t.str("refreshToken").unwrap_or_default().to_string())
            .collect::<Vec<_>>(),
        vec!["test-refresh-1".to_string(), "test-refresh-2".to_string()]
    );
    assert_eq!(e.state.refresh_max.load(Ordering::SeqCst), 1);
    e.close().await;
}

// PORT-NOTE: the tests below are added (no TS counterpart): what one turn of the JavaScript event loop guaranteed.

/// A refresh that gives `test-refresh-2` for the first token once `gate` opens, and `test-refresh-3` afterwards.
fn rotating_refresh(gate: Gate) -> RefreshImpl {
    Arc::new(move |t: AccountTokens| {
        let gate = gate.clone();
        async move {
            if t.str("refreshToken") == Some("test-refresh-1") {
                gate.await;
                return Ok(Some(
                    t.with("accessToken", "test-access-2")
                        .with("refreshToken", "test-refresh-2"),
                ));
            }
            Ok(Some(
                t.with("accessToken", "test-access-3")
                    .with("refreshToken", "test-refresh-3"),
            ))
        }
        .boxed()
    })
}

async fn first_refresh_running(e: &EpicFixture) {
    for _ in 0..200 {
        if !e.state.refresh_calls.lock().is_empty() {
            return;
        }
        sleep_ms(5).await;
    }
    panic!("the refresh never started");
}

#[tokio::test]
async fn a_forced_refresh_starts_from_the_token_a_running_import_s_refresh_stored() {
    let e = epic_fixture().await;
    let (gate, release) = gate();
    e.set_refresh(rotating_refresh(gate));
    e.store_delay.store(30, Ordering::SeqCst);
    let epic = e.epic.clone();
    let import = tokio::spawn(async move { epic.import_owned(&[StoreSourceId::Epic]).await });
    first_refresh_running(&e).await;
    let epic = e.epic.clone();
    let forced = tokio::spawn(async move { epic.epic_credential(Some(true)).await });
    for _ in 0..10 {
        sleep_ms(5).await;
    }
    release();
    let result = import.await.expect("the import task").expect("import");
    assert_eq!(result.sources[0].error, None);
    assert_eq!(
        forced.await.expect("the read task").expect("a read"),
        Some(EpicCredential {
            account_id: "test-account".to_string(),
            access_token: "test-access-3".to_string(),
        })
    );
    // The newest token is the one that stays: the import did not store its own over it.
    e.epic.epic_credential(Some(false)).await.expect("a read");
    assert_eq!(
        e.state
            .refresh_calls
            .lock()
            .iter()
            .map(|t| t.str("refreshToken").unwrap_or_default().to_string())
            .collect::<Vec<_>>(),
        vec![
            "test-refresh-1".to_string(),
            "test-refresh-2".to_string(),
            "test-refresh-3".to_string()
        ]
    );
    e.close().await;
}

#[tokio::test]
async fn sign_out_sticks_while_a_refreshed_credential_is_being_stored() {
    let e = epic_fixture().await;
    let (gate, release) = gate();
    e.set_refresh(rotating_refresh(gate));
    e.store_delay.store(50, Ordering::SeqCst);
    let epic = e.epic.clone();
    let read = tokio::spawn(async move { epic.epic_credential(Some(false)).await });
    first_refresh_running(&e).await;
    release();
    // The refresh has answered and its token is on its way to the store.
    sleep_ms(20).await;
    let status = e
        .epic
        .sign_out(StoreSourceId::Epic)
        .await
        .expect("sign out");
    assert!(!status.signed_in);
    read.await.expect("the read task").expect("a read");
    sleep_ms(100).await;
    assert!(!e.epic.epic_signed_in());
    assert!(!row_of(&e.epic, StoreSourceId::Epic).await.signed_in);
    e.close().await;
}

#[test]
fn an_error_several_waiters_share_keeps_its_type_for_each_of_them() {
    let shared = SharedError::new(http_error("HTTP 503", 503, None, "u")());
    let first = shared.clone().into_anyhow();
    assert_eq!(
        first.downcast_ref::<HttpError>().map(|err| err.status),
        Some(503)
    );
    let last = shared.into_anyhow();
    assert_eq!(
        last.downcast_ref::<HttpError>().map(|err| err.status),
        Some(503)
    );
    // A wrapping error keeps its own text.
    let wrapped =
        SharedError::new(http_error("HTTP 502", 502, None, "u")().context("lookup failed"));
    let other = wrapped.clone();
    assert_eq!(wrapped.into_anyhow().to_string(), "lookup failed");
    drop(other);
}
