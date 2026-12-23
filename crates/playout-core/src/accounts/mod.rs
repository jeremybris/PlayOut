// <generated-mods> (keep this block; module list is generated)
pub mod api;
pub mod auth_window;
#[cfg(test)]
mod auth_window_tests;
pub mod battlenet;
#[cfg(test)]
mod battlenet_tests;
pub mod ea;
#[cfg(test)]
mod ea_tests;
pub mod epic;
#[cfg(test)]
mod epic_tests;
pub mod gog;
#[cfg(test)]
mod gog_tests;
pub mod import_trace;
#[cfg(test)]
mod index_tests;
pub mod steam;
#[cfg(test)]
mod steam_tests;
#[cfg(test)]
mod store_failure_tests;
pub mod test_helpers;
pub mod token_store;
#[cfg(test)]
mod token_store_tests;
pub mod types;
pub mod ubisoft;
pub mod xbox;
#[cfg(test)]
mod xbox_tests;
// </generated-mods>
// AccountsService (docs/ARCHITECTURE.md §4.8): status rows for the Library "Settings" tab, sign-in through the auth
// window, encrypted token storage, and the owned-library import that turns a store account into greyed cards.
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::translate_vars;
use playout_shared::types::{
    AccountStatus, AccountStatusErrorKind, ClientInfo, Game, ImportOwnedResult,
    ImportOwnedResultSource, OwnedGame, PlayOutEvent, SourceId, StoreSourceId,
};
use serde_json::Value;
use tokio::task::AbortHandle;

use self::api::{
    load_json_via_window, run_owned_import, OwnedImportScope, OWNED_IMPORT_DELAYS_MS,
    OWNED_IMPORT_RETRIES,
};
use self::auth_window::{create_auth_windows, partition_for, AuthWindowDeps, AuthWindows};
use self::battlenet::{create_battlenet_account, load_product_rows};
use self::ea::EA_ACCOUNT;
use self::epic::EPIC_ACCOUNT;
use self::gog::GOG_ACCOUNT;
use self::import_trace::{describe_for_trace, format_attempt};
use self::steam::{parse_owned_apps, steam_key_tokens, STEAM_ACCOUNT, STEAM_USERDATA_URL};
use self::token_store::{AccountMeta, TokenStore};
use self::types::{
    classify_store_failure, describe_error, store_failure_message, AccountContext,
    SessionExpiredError, StoreFailure, StoreUnavailableError,
};
use self::ubisoft::{js_string, UBISOFT_ACCOUNT};
use self::xbox::XBOX_ACCOUNT;
use crate::diag_log::DiagLog;
use crate::events::EventBus;
use crate::host::BrowserWindow;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::scrapers::http::{HttpAttempt, HttpError};
use crate::scrapers::types::{EnqueueOptions, MetadataService};
use crate::services::library_service::{LibraryService, MergeOwnedOptions, RemoteMediaImport};
use crate::store::settings_store::SettingsStore;
use crate::window::MainWindowHandle;

pub use self::steam::SteamTokens;
pub use self::types::{AccountTokens, InstallSpec, StoreAccount};

/// The main window, as the accounts use it (TS: `{ get(): BrowserWindow | null; focus(): void; isFullscreen():
/// boolean }`).
pub trait AccountsWindow: Send + Sync {
    fn get(&self) -> Option<BrowserWindow>;
    fn focus(&self);
    fn is_fullscreen(&self) -> bool;
}

impl AccountsWindow for MainWindowHandle {
    fn get(&self) -> Option<BrowserWindow> {
        MainWindowHandle::get(self)
    }

    fn focus(&self) {
        MainWindowHandle::focus(self);
    }

    fn is_fullscreen(&self) -> bool {
        MainWindowHandle::is_fullscreen(self)
    }
}

/// The part of the metadata service the accounts use: `metadata.enqueue(gameIds, { seeds, coverOnly })`.
///
/// PORT-NOTE: the TS dependency was the whole `MetadataService`, of which only `enqueue` is called; the tests gave
/// an object with that one method. The narrow trait keeps that seam.
pub trait AccountsMetadata: Send + Sync {
    fn enqueue(&self, game_ids: &[String], seeds: &[RemoteMediaImport], cover_only: bool);
}

impl AccountsMetadata for MetadataService {
    fn enqueue(&self, game_ids: &[String], seeds: &[RemoteMediaImport], cover_only: bool) {
        let _ = MetadataService::enqueue(
            self,
            game_ids,
            Some(EnqueueOptions {
                seeds: Some(seeds.iter().cloned().map(Into::into).collect()),
                cover_only: Some(cover_only),
                ..Default::default()
            }),
        );
    }
}

/// Clears a partition's cookies/storage on sign-out.
pub type ClearPartition =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

pub struct AccountsDeps {
    pub settings: Arc<SettingsStore>,
    pub library: Arc<LibraryService>,
    pub events: Arc<EventBus>,
    pub metadata: Arc<dyn AccountsMetadata>,
    pub window: Arc<dyn AccountsWindow>,
    pub log: Logger,
    /// `app.getPath('userData')`: accounts.json lives there.
    pub user_data: PathBuf,
    /// resources/systems, for the Battle.net product table.
    pub resources_dir: PathBuf,
    // Injectable for tests
    pub token_store: Option<Arc<TokenStore>>,
    pub auth_windows: Option<Arc<dyn AuthWindows>>,
    pub accounts: Option<Vec<Arc<dyn StoreAccount>>>,
    /// Clears a partition's cookies/storage on sign-out; defaults to the host's session API.
    pub clear_partition: Option<ClearPartition>,
    /// Game ids with a tracked install: an import that no longer lists them must not delete their record.
    pub tracked_installs: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// An owned list was merged into the library: it may have added games.
    pub on_owned_imported: Option<Arc<dyn Fn(StoreSourceId) + Send + Sync>>,
    /// The store's account was signed out, or another account signed in over it: data read with it is stale.
    pub on_signed_out: Option<Arc<dyn Fn(StoreSourceId) + Send + Sync>>,
    /// logs/store-import.log: every HTTP attempt of an owned import and its outcome (default: nowhere).
    pub import_trace: Option<Arc<DiagLog>>,
}

/// The signed-in Epic account: its account id with a current access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicCredential {
    pub account_id: String,
    pub access_token: String,
}

/// The signed-in GOG account: its user id and refresh token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GogCredential {
    pub user_id: String,
    pub refresh_token: String,
}

pub fn session_expired_message() -> String {
    t_main("mainAccounts.sessionExpired", None)
}

/// After an import failed on the store's side (outage, rate limit, unreachable), PlayOut imports that store again by
/// itself after these waits, one at a time, then stops until the next normal import (start, scan, Import click).
pub const RETRY_LATER_MINUTES: [u32; 2] = [10, 30];

pub fn api_key_sign_out_message() -> String {
    t_main("mainAccounts.apiKeySignOut", None)
}

async fn default_clear_partition(partition: String) -> anyhow::Result<()> {
    crate::host::host().clear_partition(&partition).await
}

/// The sources an import is asked for (TS `sources?: StoreSourceId[]`): `None` is every signed-in store. Sources
/// that are not stores ('manual', 'rom') have no account and are left out.
pub trait ImportSources {
    fn into_sources(self) -> Option<Vec<StoreSourceId>>;
}

impl ImportSources for Option<Vec<StoreSourceId>> {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        self
    }
}

impl ImportSources for Option<&[StoreSourceId]> {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        self.map(<[StoreSourceId]>::to_vec)
    }
}

impl ImportSources for Vec<StoreSourceId> {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        Some(self)
    }
}

impl ImportSources for &Vec<StoreSourceId> {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        Some(self.clone())
    }
}

impl ImportSources for &[StoreSourceId] {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        Some(self.to_vec())
    }
}

impl<const N: usize> ImportSources for &[StoreSourceId; N] {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        Some(self.to_vec())
    }
}

impl ImportSources for &[SourceId] {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        Some(self.iter().filter_map(SourceId::as_store).collect())
    }
}

impl ImportSources for &Vec<SourceId> {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        self.as_slice().into_sources()
    }
}

impl<const N: usize> ImportSources for &[SourceId; N] {
    fn into_sources(self) -> Option<Vec<StoreSourceId>> {
        self.as_slice().into_sources()
    }
}

/// An error several waiters of one task share (a refresh, an Epic token read).
#[derive(Debug, Clone)]
struct SharedError(Arc<anyhow::Error>);

impl SharedError {
    fn new(err: anyhow::Error) -> Self {
        SharedError(Arc::new(err))
    }

    /// The error as it was raised.
    fn original(&self) -> &anyhow::Error {
        &self.0
    }

    /// The error itself for the last waiter. The others get a copy of an error callers tell apart by its type (the
    /// TS handed every waiter the same object), else a stand-in with the same text and causes.
    fn into_anyhow(self) -> anyhow::Error {
        let shared = match Arc::try_unwrap(self.0) {
            Ok(err) => return err,
            Err(shared) => shared,
        };
        // The outermost error only: a wrapping error keeps its own text.
        if let Some(outermost) = shared.chain().next() {
            if let Some(err) = outermost.downcast_ref::<HttpError>() {
                return anyhow::Error::new(err.clone());
            }
            if let Some(err) = outermost.downcast_ref::<SessionExpiredError>() {
                return anyhow::Error::new(err.clone());
            }
            if let Some(err) = outermost.downcast_ref::<StoreUnavailableError>() {
                return anyhow::Error::new(err.clone());
            }
        }
        anyhow::Error::new(SharedError(shared))
    }
}

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let inner: &(dyn std::error::Error + Send + Sync + 'static) = (*self.0).as_ref();
        Some(inner)
    }
}

/// Runs its closure when dropped: the `.finally(...)` of a task, also when the task is cancelled or panics.
struct Finally<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for Finally<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// What a refresh gave. The refresh stores the tokens itself, before anybody waiting for it goes on.
#[derive(Clone)]
struct Refreshed {
    tokens: AccountTokens,
    /// Why the tokens could not be stored.
    store_error: Option<SharedError>,
}

impl Refreshed {
    /// The tokens, or the error of storing them.
    fn stored(self) -> anyhow::Result<AccountTokens> {
        match self.store_error {
            Some(err) => Err(err.into_anyhow()),
            None => Ok(self.tokens),
        }
    }
}

/// The key of a refresh: shared only within one sign-in.
fn refresh_key(source: StoreSourceId, generation: u64) -> String {
    format!("{source}:{generation}")
}

type RefreshOutcome = Result<Option<Refreshed>, SharedError>;
type SharedRefresh = Shared<BoxFuture<'static, RefreshOutcome>>;
type SharedImport = Shared<BoxFuture<'static, ImportOwnedResultSource>>;
type SharedSteamRefresh = Shared<BoxFuture<'static, Option<SteamTokens>>>;
type EpicOutcome = Result<Option<EpicCredential>, SharedError>;
type SharedEpicRead = Shared<BoxFuture<'static, EpicOutcome>>;

/// The row's error; `kind: Store` marks a problem on the store's side (shown as a notice, retried by itself).
#[derive(Debug, Clone)]
struct RowError {
    text: String,
    kind: Option<AccountStatusErrorKind>,
}

#[derive(Default)]
struct State {
    importing: HashSet<StoreSourceId>,
    errors: HashMap<StoreSourceId, RowError>,
    /// One pending automatic retry per store (its id, to tell it from a later one, and its task).
    retry_timers: HashMap<StoreSourceId, (u64, AbortHandle)>,
    /// How many of RETRY_LATER_MINUTES the current outage has used.
    retry_round: HashMap<StoreSourceId, usize>,
    inflight: HashMap<StoreSourceId, (u64, SharedImport)>,
    /// Bumped by sign_out: an import that started under an older generation writes nothing back once it resumes
    /// (its refresh may take 20 s, and the user signed out in between).
    generation: HashMap<StoreSourceId, u64>,
    /// One token refresh per store at a time, keyed `<source>:<generation>`.
    refreshes: HashMap<String, (u64, SharedRefresh)>,
    steam_refresh: Option<(u64, SharedSteamRefresh)>,
    epic_reads: HashMap<bool, (u64, SharedEpicRead)>,
    next_id: u64,
    disposed: bool,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn generation_of(&self, source: StoreSourceId) -> u64 {
        self.generation.get(&source).copied().unwrap_or(0)
    }
}

struct Inner {
    settings: Arc<SettingsStore>,
    library: Arc<LibraryService>,
    events: Arc<EventBus>,
    metadata: Arc<dyn AccountsMetadata>,
    log: Logger,
    token_store: Arc<TokenStore>,
    auth_windows: Arc<dyn AuthWindows>,
    clear_partition: ClearPartition,
    accounts: IndexMap<StoreSourceId, Arc<dyn StoreAccount>>,
    tracked_installs: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    on_owned_imported: Option<Arc<dyn Fn(StoreSourceId) + Send + Sync>>,
    on_signed_out: Option<Arc<dyn Fn(StoreSourceId) + Send + Sync>>,
    trace: Option<Arc<DiagLog>>,
    state: Mutex<State>,
    /// Held while a stored credential changes together with the generation it belongs to.
    ///
    /// PORT-NOTE: added. Checking the generation and writing the credential was one turn of the JavaScript event
    /// loop; on several threads a sign-out could come between the two, and the refresh would sign the account back in.
    credential_writes: tokio::sync::Mutex<()>,
}

/// The accounts service. Cloning gives another handle on the same service.
#[derive(Clone)]
pub struct AccountsService {
    inner: Arc<Inner>,
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn tr(key: &str) -> String {
    t_main(key, None)
}

pub async fn create_accounts_service(deps: AccountsDeps) -> anyhow::Result<AccountsService> {
    let log = deps.log.clone();
    let token_store = match deps.token_store {
        Some(token_store) => token_store,
        None => Arc::new(TokenStore::new(
            deps.user_data.join("accounts.json"),
            log.clone(),
            None,
        )),
    };
    token_store.load().await?;
    let auth_windows = match deps.auth_windows {
        Some(auth_windows) => auth_windows,
        None => {
            let window = deps.window.clone();
            create_auth_windows(AuthWindowDeps {
                parent: Arc::new(move || window.get()),
                log: log.clone(),
            })
        }
    };
    let clear_partition: ClearPartition = deps.clear_partition.unwrap_or_else(|| {
        Arc::new(|partition: String| default_clear_partition(partition).boxed())
    });

    let mut accounts: IndexMap<StoreSourceId, Arc<dyn StoreAccount>> = IndexMap::new();
    match deps.accounts {
        Some(list) => {
            for a in list {
                accounts.insert(a.source(), a);
            }
        }
        None => {
            let battlenet_products = load_product_rows(&deps.resources_dir, &log).await;
            let battlenet: Arc<dyn StoreAccount> =
                Arc::new(create_battlenet_account(move || battlenet_products.clone()));
            for a in [
                STEAM_ACCOUNT.clone(),
                EPIC_ACCOUNT.clone(),
                GOG_ACCOUNT.clone(),
                EA_ACCOUNT.clone(),
                battlenet,
                UBISOFT_ACCOUNT.clone(),
                XBOX_ACCOUNT.clone(),
            ] {
                accounts.insert(a.source(), a);
            }
        }
    }

    let service = AccountsService {
        inner: Arc::new(Inner {
            settings: deps.settings,
            library: deps.library,
            events: deps.events,
            metadata: deps.metadata,
            log: log.clone(),
            token_store,
            auth_windows,
            clear_partition,
            accounts,
            tracked_installs: deps.tracked_installs,
            on_owned_imported: deps.on_owned_imported,
            on_signed_out: deps.on_signed_out,
            trace: deps.import_trace,
            state: Mutex::new(State::default()),
            credential_writes: tokio::sync::Mutex::new(()),
        }),
    };

    // One line per start so a support log shows which stores are signed in (names only, never credentials).
    let rows = service.get_accounts().await;
    log.info(format!(
        "accounts: {}",
        rows.iter()
            .map(|r| {
                let state = if !r.supported {
                    "unsupported".to_string()
                } else if r.signed_in {
                    match r.display_name.as_deref().filter(|name| !name.is_empty()) {
                        Some(name) => format!("signed in ({name})"),
                        None => "signed in".to_string(),
                    }
                } else {
                    "signed out".to_string()
                };
                format!("{}={state}", r.source)
            })
            .collect::<Vec<_>>()
            .join(" ")
    ));

    Ok(service)
}

impl AccountsService {
    fn log(&self) -> &Logger {
        &self.inner.log
    }

    fn trace(&self, text: &str) {
        if let Some(trace) = &self.inner.trace {
            trace.line(text);
        }
    }

    fn disposed(&self) -> bool {
        self.inner.state.lock().disposed
    }

    fn generation_of(&self, source: StoreSourceId) -> u64 {
        self.inner.state.lock().generation_of(source)
    }

    /// Start the store's next generation (a sign-in or a sign-out); call it with `credential_writes` held.
    fn next_generation(&self, source: StoreSourceId) -> u64 {
        let mut state = self.inner.state.lock();
        let next = state.generation_of(source) + 1;
        state.generation.insert(source, next);
        next
    }

    /// What a sign-out leaves of a store: no credential, no last import, no error, no pending retry.
    fn forget(&self, source: StoreSourceId) {
        self.inner.token_store.delete(source);
        self.inner.state.lock().errors.remove(&source);
        self.cancel_retry(source);
    }

    fn has(&self, source: StoreSourceId) -> bool {
        self.inner.accounts.contains_key(&source)
    }

    fn tracked_installs(&self) -> HashSet<String> {
        self.inner
            .tracked_installs
            .as_ref()
            .map(|tracked| tracked().into_iter().collect())
            .unwrap_or_default()
    }

    fn signed_out(&self, source: StoreSourceId) {
        if let Some(on_signed_out) = &self.inner.on_signed_out {
            on_signed_out(source);
        }
    }

    fn set_error(&self, source: StoreSourceId, text: String, kind: Option<AccountStatusErrorKind>) {
        self.inner
            .state
            .lock()
            .errors
            .insert(source, RowError { text, kind });
    }

    /// The store module (install spec, confirm message) for the install service.
    pub fn account(&self, source: StoreSourceId) -> anyhow::Result<Arc<dyn StoreAccount>> {
        self.inner
            .accounts
            .get(&source)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown store {source}"))
    }

    fn context(&self, source: StoreSourceId) -> AccountContext {
        AccountContext {
            settings: self.inner.settings.get(),
            log: self.inner.log.clone(),
            hidden: self.inner.auth_windows.hidden(source),
        }
    }

    /// One token refresh per store at a time (an import, the Steam credential and the Epic token can all start
    /// one): a store that rotates refresh tokens would refuse the second as a dead session. Shared only within one
    /// sign-in: after a sign-out or a new sign-in the old account's refresh is not joined.
    ///
    /// The refresh runs as a task of its own, so it ends (and its `finally` runs) whoever stops waiting for it.
    /// `started` is the generation the tokens were read under.
    ///
    /// PORT-NOTE: each TS caller stored the refreshed tokens itself, right after its await. With several threads
    /// another waiter (the GOG credential, a forced Epic refresh) could read the spent refresh token before that, or
    /// a late caller could store it over a newer one; so the refresh stores what it got before it counts as done.
    fn shared_refresh(
        &self,
        source: StoreSourceId,
        account: &Arc<dyn StoreAccount>,
        tokens: AccountTokens,
        started: u64,
    ) -> SharedRefresh {
        // Outside the lock: the settings store and the auth windows have locks of their own.
        let ctx = self.context(source);
        let mut state = self.inner.state.lock();
        let key = refresh_key(source, started);
        if let Some((_, running)) = state.refreshes.get(&key) {
            return running.clone();
        }
        let id = state.id();
        let service = self.clone();
        let account = account.clone();
        let task_key = key.clone();
        let handle = crate::main_process::spawn_awaited(async move {
            let inner = service.inner.clone();
            let _finally = Finally(Some(move || {
                let mut state = inner.state.lock();
                if state
                    .refreshes
                    .get(&task_key)
                    .is_some_and(|(running, _)| *running == id)
                {
                    state.refreshes.remove(&task_key);
                }
            }));
            service
                .refresh_and_store(source, &account, &tokens, &ctx, started)
                .await
        });
        let task: SharedRefresh = async move {
            match handle.await {
                Ok(outcome) => outcome,
                Err(err) => Err(SharedError::new(anyhow::anyhow!(
                    "the token refresh stopped: {err}"
                ))),
            }
        }
        .boxed()
        .shared();
        state.refreshes.insert(key, (id, task.clone()));
        task
    }

    async fn refresh_and_store(
        &self,
        source: StoreSourceId,
        account: &Arc<dyn StoreAccount>,
        tokens: &AccountTokens,
        ctx: &AccountContext,
        started: u64,
    ) -> RefreshOutcome {
        let refreshed = account
            .refresh(tokens, ctx)
            .await
            .map_err(SharedError::new)?;
        let Some(fresh) = refreshed else {
            return Ok(None);
        };
        // API-key credentials live in Settings; tokens that came back as they were are stored already.
        let store_error = if fresh.kind == "apikey" || fresh == *tokens {
            None
        } else {
            self.store_tokens(source, &fresh, started)
                .await
                .err()
                .map(SharedError::new)
        };
        Ok(Some(Refreshed {
            tokens: fresh,
            store_error,
        }))
    }

    /// Store a refreshed credential, unless the sign-in it belongs to (`started`) has ended meanwhile.
    async fn store_tokens(
        &self,
        source: StoreSourceId,
        tokens: &AccountTokens,
        started: u64,
    ) -> anyhow::Result<()> {
        let _writing = self.inner.credential_writes.lock().await;
        if self.abandoned(source, started) {
            return Ok(());
        }
        self.inner.token_store.set(source, tokens).await
    }

    /// The refresh of the store running now, if any.
    fn running_refresh(&self, source: StoreSourceId) -> Option<SharedRefresh> {
        let state = self.inner.state.lock();
        state
            .refreshes
            .get(&refresh_key(source, state.generation_of(source)))
            .map(|(_, running)| running.clone())
    }

    /// The stored credential, or for Steam the API key from Settings when nothing is stored.
    async fn tokens_for(&self, source: StoreSourceId) -> Option<AccountTokens> {
        if let Some(stored) = self.inner.token_store.get(source).await {
            return Some(stored);
        }
        if source == StoreSourceId::Steam {
            return steam_key_tokens(&self.inner.settings.get()).map(AccountTokens::from);
        }
        None
    }

    async fn status(&self, source: StoreSourceId, a: &Arc<dyn StoreAccount>) -> AccountStatus {
        let tokens = if a.supported() {
            self.tokens_for(source).await
        } else {
            None
        };
        let meta = self.inner.token_store.meta(source);
        let (importing, error) = {
            let state = self.inner.state.lock();
            (
                state.importing.contains(&source),
                state.errors.get(&source).cloned(),
            )
        };
        let mut row = AccountStatus {
            source,
            supported: a.supported(),
            reason: a.reason().filter(|reason| !reason.is_empty()),
            signed_in: tokens.is_some(),
            display_name: None,
            last_import_at: None,
            last_import_count: None,
            importing,
            via_settings: None,
            error: None,
            error_kind: None,
        };
        if let Some(tokens) = &tokens {
            if tokens.kind == "apikey" {
                row.via_settings = Some(true);
            }
            // `a ?? b ?? c ?? d`, then `if (name)`.
            let name = meta
                .display_name
                .clone()
                .or_else(|| tokens.str("accountName").map(str::to_string))
                .or_else(|| tokens.str("displayName").map(str::to_string))
                .or_else(|| tokens.str("gamertag").map(str::to_string));
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                row.display_name = Some(name);
            }
            if tokens.kind == "apikey"
                && !meta
                    .display_name
                    .as_deref()
                    .is_some_and(|name| !name.is_empty())
            {
                let steam_id64 = tokens
                    .get("steamId64")
                    .map(js_string)
                    .unwrap_or_else(|| "undefined".to_string());
                row.display_name = Some(format!("{steam_id64} (API key)"));
            }
        }
        row.last_import_at = meta.last_import_at.filter(|at| !at.is_empty());
        row.last_import_count = meta.last_import_count;
        if let Some(error) = error {
            row.error = Some(error.text);
            row.error_kind = error.kind;
        }
        row
    }

    pub async fn get_accounts(&self) -> Vec<AccountStatus> {
        let mut rows = Vec::new();
        // STORE_SOURCES order; a store without a module (an injected subset in tests) has no row.
        for source in StoreSourceId::ALL {
            if let Some(a) = self.inner.accounts.get(source) {
                rows.push(self.status(*source, a).await);
            }
        }
        rows
    }

    async fn emit_changed(&self) {
        if self.disposed() {
            return;
        }
        let rows = self.get_accounts().await;
        self.inner.events.emit(PlayOutEvent::AccountsChanged(rows));
    }

    /// The credential is dead: forget it (API-key credentials live in Settings and stay) and tell the user. False
    /// (and nothing done) when the sign-in it belongs to (`started`) has ended meanwhile.
    async fn drop_session(
        &self,
        source: StoreSourceId,
        tokens: &AccountTokens,
        started: u64,
    ) -> bool {
        let stored = tokens.kind != "apikey";
        {
            let _writing = self.inner.credential_writes.lock().await;
            if self.abandoned(source, started) {
                return false;
            }
            if stored {
                self.inner.token_store.delete(source);
            }
            self.set_error(source, session_expired_message(), None);
        }
        if stored {
            self.signed_out(source);
        }
        true
    }

    /// Drop the store's pending automatic retry and forget how many the current outage used.
    fn cancel_retry(&self, source: StoreSourceId) {
        let mut state = self.inner.state.lock();
        if let Some((_, timer)) = state.retry_timers.remove(&source) {
            timer.abort();
        }
        state.retry_round.remove(&source);
    }

    /// After a store-side failure: import the store again in 10 minutes, then (if that failed too) in 30, then
    /// stop. A failure of a normal import (start, scan, Import click) starts the sequence over. Never more than one
    /// timer per store. Returns the wait in minutes, or `None` when no retry was scheduled.
    fn schedule_retry(&self, source: StoreSourceId, via_retry: bool) -> Option<u32> {
        let mut state = self.inner.state.lock();
        if let Some((_, pending)) = state.retry_timers.remove(&source) {
            pending.abort();
        }
        let round = if via_retry {
            state.retry_round.get(&source).copied().unwrap_or(0)
        } else {
            0
        };
        if state.disposed || round >= RETRY_LATER_MINUTES.len() {
            state.retry_round.remove(&source);
            return None;
        }
        let minutes = RETRY_LATER_MINUTES[round];
        state.retry_round.insert(source, round + 1);
        let id = state.id();
        let service = self.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(u64::from(minutes) * 60)).await;
            let joins = {
                let mut state = service.inner.state.lock();
                // Replaced or cancelled while it was about to fire.
                if !state
                    .retry_timers
                    .get(&source)
                    .is_some_and(|(pending, _)| *pending == id)
                {
                    return;
                }
                state.retry_timers.remove(&source);
                if state.disposed {
                    return;
                }
                state.inflight.contains_key(&source)
            };
            service.log().info(format!(
                "{source}: retrying the owned import after the store-side failure"
            ));
            service.trace(&format!(
                "{source}: automatic retry after {minutes} min{}",
                if joins {
                    " (joins the running import)"
                } else {
                    ""
                }
            ));
            // The import is a task of its own (start_import); nothing waits for it here.
            let _ = service.start_import(source, true);
        });
        state
            .retry_timers
            .insert(source, (id, timer.abort_handle()));
        Some(minutes)
    }

    /// The store's display name for messages ('Steam', 'Epic Games').
    fn display_store(&self, source: StoreSourceId, a: &Arc<dyn StoreAccount>) -> String {
        match STORE_PLATFORMS.get(&source) {
            Some(platform) => platform.name.clone(),
            None => a.store_name(),
        }
    }

    /// The API calls of a store's owned fetch: slower retries, each attempt traced, retry lines into main.log.
    fn owned_scope(&self, source: StoreSourceId) -> OwnedImportScope {
        let service = self.clone();
        OwnedImportScope {
            retries: OWNED_IMPORT_RETRIES,
            delays_ms: OWNED_IMPORT_DELAYS_MS.to_vec(),
            on_attempt: Some(Arc::new(move |attempt: &HttpAttempt| {
                service.trace(&format_attempt(source.as_str(), attempt));
                // The HTTP module writes its retry lines at debug level, which main.log does not keep.
                // PORT-NOTE: the TS handed it a logger whose `debug` wrote at info level; a `Logger` is not an
                // object of functions here, so the same line is written from the attempt it reports.
                if let Some(retry_in_ms) = &attempt.retry_in_ms {
                    let what = if attempt.status != 0 {
                        format!("HTTP {}", attempt.status)
                    } else {
                        attempt
                            .error
                            .clone()
                            .unwrap_or_else(|| "no answer".to_string())
                    };
                    service.log().info(format!(
                        "{what} for {}; retry {}/{} in {retry_in_ms} ms",
                        attempt.url,
                        attempt.attempt,
                        attempt.attempts.saturating_sub(1)
                    ));
                }
            })),
            log: None,
        }
    }

    /// One `enqueue` for the import (ARCHITECTURE.md §4.6 "Art pipeline"): the store's cover / hero / logo / icon
    /// URLs are the cover lane's seeds (covers first, 8 downloads in flight, Steam / GOG / Epic 404 fallbacks,
    /// library writes batched), the local caches and direct URLs cover the games whose seed failed, and the full
    /// lane fills text, HLTB and the other art afterwards. With auto-scrape off only the seeds and the local caches
    /// are used.
    fn finish_import(&self, new_game_ids: &[String], media: &[RemoteMediaImport]) {
        if self.disposed() || (new_game_ids.is_empty() && media.is_empty()) {
            return;
        }
        let mut ids: Vec<String> = new_game_ids.to_vec();
        ids.extend(media.iter().map(|m| m.game_id.clone()));
        self.inner
            .metadata
            .enqueue(&ids, media, !self.inner.settings.get().scrapers.auto_scrape);
    }

    /// A store-side failure (outage, rate limit, unreachable): the row shows a notice that names the store, not
    /// PlayOut, and one automatic retry is scheduled. The library is not touched.
    fn store_side_failure(
        &self,
        source: StoreSourceId,
        a: &Arc<dyn StoreAccount>,
        err: &anyhow::Error,
        failure: &StoreFailure,
        via_retry: bool,
        phase: &str,
    ) -> String {
        let minutes = self.schedule_retry(source, via_retry);
        let message = store_failure_message(&self.display_store(source, a), failure, minutes);
        let retry = match minutes {
            Some(minutes) => format!("retry in {minutes} min"),
            None => "no automatic retry left".to_string(),
        };
        self.log().warn(format!(
            "{source}: {phase} failed on the store's side ({}), library unchanged; {retry}: {}",
            failure.kind,
            describe_error(err)
        ));
        self.trace(&format!(
            "{source}: outcome store unavailable ({}{}) during {phase}; {retry}: {}",
            failure.kind,
            match failure.status.filter(|status| *status != 0) {
                Some(status) => format!(" HTTP {status}"),
                None => String::new(),
            },
            describe_for_trace(err)
        ));
        self.set_error(source, message.clone(), Some(AccountStatusErrorKind::Store));
        message
    }

    /// The generation the import belongs to has passed: a sign-out in the meantime makes every write a no-op.
    fn abandoned(&self, source: StoreSourceId, started: u64) -> bool {
        let state = self.inner.state.lock();
        state.disposed || state.generation_of(source) != started
    }

    async fn session_expired(
        &self,
        source: StoreSourceId,
        current: &AccountTokens,
        started: u64,
        result: &mut ImportOwnedResultSource,
    ) {
        if !self.drop_session(source, current, started).await {
            return;
        }
        self.cancel_retry(source);
        self.trace(&format!("{source}: outcome session expired"));
        result.error = Some(session_expired_message());
    }

    async fn fetch_owned(
        &self,
        source: StoreSourceId,
        a: &Arc<dyn StoreAccount>,
        current: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        run_owned_import(self.owned_scope(source), || a.fetch_owned(current, ctx)).await
    }

    async fn import_one(&self, source: StoreSourceId, via_retry: bool) -> ImportOwnedResultSource {
        let mut result = ImportOwnedResultSource {
            id: source,
            imported: 0,
            added: 0,
            removed: 0,
            error: None,
        };
        let a = match self.account(source) {
            Ok(a) => a,
            Err(err) => {
                result.error = Some(err.to_string());
                return result;
            }
        };
        if !a.supported() {
            result.error = Some(
                a.reason()
                    .unwrap_or_else(|| tr("mainAccounts.notSupported")),
            );
            return result;
        }
        // The generation this import belongs to; a sign-out in the meantime makes every write below a no-op.
        // PORT-NOTE: taken before the tokens are read (TS: right after), so tokens of an account that is signed out
        // meanwhile never pass for the next one's.
        let started = self.generation_of(source);
        let Some(tokens) = self.tokens_for(source).await else {
            result.error = Some(tr("mainAccounts.notSignedIn"));
            return result;
        };
        {
            let mut state = self.inner.state.lock();
            state.importing.insert(source);
            state.errors.remove(&source);
        }
        self.emit_changed().await;
        let started_at = Instant::now();
        self.trace(&format!(
            "{source}: owned import started{}",
            if via_retry { " (automatic retry)" } else { "" }
        ));
        if let Err(err) = self
            .import_run(
                source,
                &a,
                tokens,
                via_retry,
                started,
                started_at,
                &mut result,
            )
            .await
        {
            let message = describe_error(&err);
            let abandoned = self.abandoned(source, started);
            let failure = if abandoned {
                None
            } else {
                classify_store_failure(&err)
            };
            match failure {
                Some(failure) => {
                    result.error = Some(self.store_side_failure(
                        source,
                        &a,
                        &err,
                        &failure,
                        via_retry,
                        "owned import",
                    ));
                }
                None => {
                    self.log()
                        .error(format!("{source}: owned import failed: {message}"));
                    self.trace(&format!(
                        "{source}: outcome error: {}",
                        describe_for_trace(&err)
                    ));
                    if !self.abandoned(source, started) {
                        self.cancel_retry(source);
                        self.set_error(
                            source,
                            t_main(
                                "mainAccounts.importFailed",
                                Some(&translate_vars! { "error" => message.as_str() }),
                            ),
                            None,
                        );
                    }
                    result.error = Some(message);
                }
            }
        }
        // finally
        self.inner.state.lock().importing.remove(&source);
        self.inner.token_store.flush().await;
        self.emit_changed().await;
        result
    }

    /// The body of `import_one`'s `try`: `Ok` when the row is final (imported, or its error set), `Err` for what
    /// the TS `catch` handled.
    #[allow(clippy::too_many_arguments)]
    async fn import_run(
        &self,
        source: StoreSourceId,
        a: &Arc<dyn StoreAccount>,
        mut tokens: AccountTokens,
        via_retry: bool,
        started: u64,
        started_at: Instant,
        result: &mut ImportOwnedResultSource,
    ) -> anyhow::Result<()> {
        let ctx = self.context(source);
        // Only the store saying "dead" (`None`) forgets the credential. A failed refresh (timeout, offline, 5xx)
        // says nothing about the session: the tokens and the previous owned list stay and the next import tries
        // again.
        let refreshed = match self
            .shared_refresh(source, a, tokens.clone(), started)
            .await
        {
            Ok(refreshed) => refreshed,
            Err(shared) => {
                if self.abandoned(source, started) {
                    return Ok(());
                }
                let err = shared.original();
                if let Some(failure) = classify_store_failure(err) {
                    result.error = Some(self.store_side_failure(
                        source,
                        a,
                        err,
                        &failure,
                        via_retry,
                        "sign-in refresh",
                    ));
                    return Ok(());
                }
                let message = match err.downcast_ref::<StoreUnavailableError>() {
                    Some(unavailable) => unavailable.message.clone(),
                    None => t_main(
                        "mainAccounts.couldNotReach",
                        Some(&translate_vars! { "store" => a.store_name() }),
                    ),
                };
                self.log().warn(format!(
                    "{source}: refresh failed, keeping the credential: {}",
                    describe_error(err)
                ));
                self.trace(&format!(
                    "{source}: outcome refresh failed: {}",
                    describe_for_trace(err)
                ));
                self.cancel_retry(source);
                self.set_error(source, message.clone(), None);
                result.error = Some(message);
                return Ok(());
            }
        };
        if self.abandoned(source, started) {
            return Ok(());
        }
        let Some(refreshed) = refreshed else {
            self.session_expired(source, &tokens, started, result).await;
            return Ok(());
        };
        tokens = refreshed.stored()?;

        let owned = match self.fetch_owned(source, a, &tokens, &ctx).await {
            Ok(owned) => owned,
            Err(err) => {
                if self.abandoned(source, started) {
                    return Ok(());
                }
                if err.downcast_ref::<SessionExpiredError>().is_none() {
                    return Err(err);
                }
                // One more refresh on an authentication error, then the session counts as dead. Through
                // `shared_refresh` like the first: a refresh started meanwhile (the Steam credential, the Epic
                // token) is joined, never run next to this one, which would spend a rotating refresh token twice.
                let again = self
                    .shared_refresh(source, a, tokens.clone(), started)
                    .await
                    .map_err(SharedError::into_anyhow)?;
                if self.abandoned(source, started) {
                    return Ok(());
                }
                let Some(again) = again else {
                    self.session_expired(source, &tokens, started, result).await;
                    return Ok(());
                };
                tokens = again.stored()?;
                match self.fetch_owned(source, a, &tokens, &ctx).await {
                    Ok(owned) => owned,
                    Err(err2) => {
                        if self.abandoned(source, started) {
                            return Ok(());
                        }
                        if err2.downcast_ref::<SessionExpiredError>().is_none() {
                            return Err(err2);
                        }
                        self.session_expired(source, &tokens, started, result).await;
                        return Ok(());
                    }
                }
            }
        };
        if self.abandoned(source, started) {
            return Ok(());
        }
        self.cancel_retry(source);

        let merge = self.inner.library.merge_owned(
            source,
            &owned,
            MergeOwnedOptions {
                keep_ids: Some(self.tracked_installs()),
            },
        );
        if let Some(platform) = STORE_PLATFORMS.get(&source) {
            self.inner.library.register_platforms(&[platform.clone()]);
        }
        if let Some(on_owned_imported) = &self.inner.on_owned_imported {
            on_owned_imported(source);
        }
        result.imported = owned.len() as i64;
        result.added = merge.added as i64;
        result.removed = merge.removed as i64;
        self.inner.token_store.set_meta(
            source,
            AccountMeta {
                display_name: None,
                last_import_at: Some(now_iso()),
                last_import_count: Some(owned.len() as i64),
            },
        );
        self.log().info(format!(
            "{source}: imported {} owned game(s): {} added, {} updated, {} removed",
            owned.len(),
            merge.added,
            merge.updated,
            merge.removed
        ));
        self.trace(&format!(
            "{source}: outcome imported {} game(s): {} added, {} removed, in {:.1} s",
            owned.len(),
            merge.added,
            merge.removed,
            started_at.elapsed().as_secs_f64()
        ));
        self.finish_import(&merge.new_game_ids, &merge.remote_media);
        Ok(())
    }

    /// The import of a store running now, or a new one. It is a task of its own: it ends (and the row stops
    /// "importing") whoever stops waiting for it.
    fn start_import(&self, source: StoreSourceId, via_retry: bool) -> SharedImport {
        let mut state = self.inner.state.lock();
        if let Some((_, existing)) = state.inflight.get(&source) {
            return existing.clone();
        }
        let id = state.id();
        let service = self.clone();
        let handle = crate::main_process::spawn_awaited(async move {
            let inner = service.inner.clone();
            let _finally = Finally(Some(move || {
                let mut state = inner.state.lock();
                if state
                    .inflight
                    .get(&source)
                    .is_some_and(|(running, _)| *running == id)
                {
                    state.inflight.remove(&source);
                    // Already done by an import that ran to its end; not by one that panicked.
                    state.importing.remove(&source);
                }
            }));
            service.import_one(source, via_retry).await
        });
        let task: SharedImport = async move {
            match handle.await {
                Ok(row) => row,
                Err(err) => ImportOwnedResultSource {
                    id: source,
                    imported: 0,
                    added: 0,
                    removed: 0,
                    error: Some(format!("the import stopped: {err}")),
                },
            }
        }
        .boxed()
        .shared();
        state.inflight.insert(source, (id, task.clone()));
        task
    }

    /// PORT-NOTE: `sources` takes what the callers have (`None`, a list of `StoreSourceId`, or the scan's
    /// `SourceId`s), see [`ImportSources`]. The import itself never fails; the `Result` is the TS promise.
    pub async fn import_owned(
        &self,
        sources: impl ImportSources,
    ) -> anyhow::Result<ImportOwnedResult> {
        Ok(self.run_imports(sources.into_sources(), false).await)
    }

    /// `via_retry`: started by the automatic retry after a store-side failure (continues its 10 / 30 min sequence).
    async fn run_imports(
        &self,
        sources: Option<Vec<StoreSourceId>>,
        via_retry: bool,
    ) -> ImportOwnedResult {
        let named = sources.is_some();
        let mut wanted: Vec<StoreSourceId> = Vec::new();
        for source in sources.unwrap_or_else(|| StoreSourceId::ALL.to_vec()) {
            let Some(a) = self.inner.accounts.get(&source) else {
                continue;
            };
            if wanted.contains(&source) || !a.supported() {
                continue;
            }
            if !named && self.tokens_for(source).await.is_none() {
                continue;
            }
            wanted.push(source);
        }
        let tasks: Vec<SharedImport> = wanted
            .into_iter()
            .map(|source| self.start_import(source, via_retry))
            .collect();
        ImportOwnedResult {
            sources: futures::future::join_all(tasks).await,
        }
    }

    /// The Steam credential for other services (achievements): the signed-in account's token, or the Settings API
    /// key. `refresh` mints a new access token first (Steam refused the stored one); `None` when Steam is signed
    /// out.
    pub async fn steam_credential(&self, refresh: Option<bool>) -> Option<SteamTokens> {
        let refresh = refresh.unwrap_or(false);
        if !self.has(StoreSourceId::Steam) || self.disposed() {
            return None;
        }
        // Taken before the read: a sign-out meanwhile writes nothing back.
        let started = self.generation_of(StoreSourceId::Steam);
        let tokens = self.tokens_for(StoreSourceId::Steam).await?;
        if !refresh || tokens.kind != "web" {
            return SteamTokens::try_from(&tokens).ok();
        }
        // One refresh at a time; the import refreshes too, and both write the same store entry.
        let task = {
            let mut state = self.inner.state.lock();
            match &state.steam_refresh {
                Some((_, running)) => running.clone(),
                None => {
                    let id = state.id();
                    let service = self.clone();
                    let handle = crate::main_process::spawn_awaited(async move {
                        let inner = service.inner.clone();
                        let _finally = Finally(Some(move || {
                            let mut state = inner.state.lock();
                            if state
                                .steam_refresh
                                .as_ref()
                                .is_some_and(|(running, _)| *running == id)
                            {
                                state.steam_refresh = None;
                            }
                        }));
                        service.refresh_steam(tokens, started).await
                    });
                    let task: SharedSteamRefresh =
                        async move { handle.await.ok().flatten() }.boxed().shared();
                    state.steam_refresh = Some((id, task.clone()));
                    task
                }
            }
        };
        task.await
    }

    async fn refresh_steam(&self, tokens: AccountTokens, started: u64) -> Option<SteamTokens> {
        let source = StoreSourceId::Steam;
        let account = self.account(source).ok()?;
        let refreshed = match self
            .shared_refresh(source, &account, tokens.clone(), started)
            .await
        {
            Ok(refreshed) => refreshed,
            Err(err) => {
                self.log().warn(format!(
                    "steam: token refresh failed: {}",
                    describe_error(err.original())
                ));
                return None;
            }
        };
        if self.abandoned(source, started) {
            return None;
        }
        let Some(refreshed) = refreshed else {
            if !self.drop_session(source, &tokens, started).await {
                return None;
            }
            self.emit_changed().await;
            return steam_key_tokens(&self.inner.settings.get()).map(SteamTokens::Apikey);
        };
        // PORT-NOTE: a credential that could not be stored rejected the TS promise; this method has no error to
        // give (`None` is "signed out"), so it is logged and the fresh token is still handed out.
        if let Some(err) = &refreshed.store_error {
            self.log().warn(format!(
                "steam: the refreshed token could not be stored: {}",
                describe_error(err.original())
            ));
        }
        SteamTokens::try_from(&refreshed.tokens).ok()
    }

    /// The signed-in GOG account for GOG's achievements (achievements/gog.rs): its user id and refresh token, which
    /// GOG exchanges for a game's own token as Galaxy does. Read after any refresh in progress; never changed here.
    /// `None` when GOG is signed out.
    pub async fn gog_credential(&self) -> Option<GogCredential> {
        let source = StoreSourceId::Gog;
        if !self.has(source) || self.disposed() {
            return None;
        }
        // A refresh in progress may replace the refresh token: read the one it stores.
        if let Some(running) = self.running_refresh(source) {
            let _ = running.await;
        }
        let tokens = self.tokens_for(source).await?;
        if self.disposed() {
            return None;
        }
        let user_id = tokens.str("userId").filter(|id| !id.is_empty())?;
        let refresh_token = tokens
            .str("refreshToken")
            .filter(|token| !token.is_empty())?;
        Some(GogCredential {
            user_id: user_id.to_string(),
            refresh_token: refresh_token.to_string(),
        })
    }

    /// A current Epic access token for other services (install sizes from Epic's manifests), refreshed first when
    /// it is about to expire (`refresh`: refreshed now, Epic refused it); `None` when Epic is signed out or cannot
    /// be reached.
    pub async fn epic_access_token(&self, refresh: Option<bool>) -> Option<String> {
        // Install sizes only need a token or none: a refresh that could not reach Epic is "none" here.
        self.epic_credential(refresh)
            .await
            .ok()
            .flatten()
            .map(|credential| credential.access_token)
    }

    /// The signed-in Epic account for Epic's achievements (achievements/epic.rs): its account id with a current
    /// access token, as epic_access_token gives it (`refresh`: refreshed now, Epic refused it). Never logged.
    /// `None` when Epic is signed out (or Epic ended the session); fails when the token could not be refreshed
    /// (Epic out of reach).
    pub async fn epic_credential(
        &self,
        refresh: Option<bool>,
    ) -> anyhow::Result<Option<EpicCredential>> {
        let force = refresh.unwrap_or(false);
        if !self.has(StoreSourceId::Epic) || self.disposed() {
            return Ok(None);
        }
        let task = {
            let mut state = self.inner.state.lock();
            // One at a time: a whole scan asks for the token, and every refresh writes the same store entry.
            match state.epic_reads.get(&force) {
                Some((_, running)) => running.clone(),
                None => {
                    // The other kind of read still running (forced vs not): this one starts from what it stores,
                    // never from the same refresh token (Epic may have spent it, and refusing it would sign Epic
                    // out).
                    let other = state
                        .epic_reads
                        .get(&!force)
                        .map(|(_, running)| running.clone());
                    let id = state.id();
                    let service = self.clone();
                    let handle = crate::main_process::spawn_awaited(async move {
                        let inner = service.inner.clone();
                        let _finally = Finally(Some(move || {
                            let mut state = inner.state.lock();
                            if state
                                .epic_reads
                                .get(&force)
                                .is_some_and(|(running, _)| *running == id)
                            {
                                state.epic_reads.remove(&force);
                            }
                        }));
                        service
                            .read_epic(force, other)
                            .await
                            .map_err(SharedError::new)
                    });
                    let task: SharedEpicRead = async move {
                        match handle.await {
                            Ok(outcome) => outcome,
                            Err(err) => Err(SharedError::new(anyhow::anyhow!(
                                "the Epic token read stopped: {err}"
                            ))),
                        }
                    }
                    .boxed()
                    .shared();
                    state.epic_reads.insert(force, (id, task.clone()));
                    task
                }
            }
        };
        task.await.map_err(SharedError::into_anyhow)
    }

    async fn read_epic(
        &self,
        force: bool,
        other: Option<SharedEpicRead>,
    ) -> anyhow::Result<Option<EpicCredential>> {
        let source = StoreSourceId::Epic;
        if let Some(other) = other {
            let _ = other.await;
        }
        // A forced refresh waits for one already running (the import's, an expiry refresh) and starts from what
        // it stored: the refresh token it used may be spent.
        if force {
            if let Some(running) = self.running_refresh(source) {
                let _ = running.await;
            }
        }
        // Taken before the read: a sign-out while the token is read or refreshed writes nothing back.
        let started = self.generation_of(source);
        let Some(tokens) = self.tokens_for(source).await else {
            return Ok(None);
        };
        if self.abandoned(source, started) {
            return Ok(None);
        }
        // A forced refresh: the token looks expired to the store module, which then always asks Epic for a new
        // one (`new Date(0).toISOString()`).
        let asked = if force {
            tokens.clone().with("expiresAt", "1970-01-01T00:00:00.000Z")
        } else {
            tokens.clone()
        };
        let account = self.account(source)?;
        // A token that is not about to expire comes back as it is.
        let refreshed = match self.shared_refresh(source, &account, asked, started).await {
            Ok(refreshed) => refreshed,
            Err(err) => {
                // Epic could not be reached (still signed in): the caller tries again later, it is no sign-out.
                self.log().debug(format!(
                    "epic: token refresh failed: {}",
                    describe_error(err.original())
                ));
                return Err(err.into_anyhow());
            }
        };
        if self.abandoned(source, started) {
            return Ok(None);
        }
        let Some(refreshed) = refreshed else {
            if self.drop_session(source, &tokens, started).await {
                self.emit_changed().await;
            }
            return Ok(None);
        };
        // The refresh stored them. PORT-NOTE: TS compared identities (`refreshed !== tokens`) to skip a record that
        // came back as it was; the refresh compares the records.
        let refreshed = refreshed.stored()?;
        let access_token = refreshed
            .str("accessToken")
            .filter(|token| !token.is_empty());
        // `refreshed.accountId ?? tokens.accountId`.
        let account_id = refreshed
            .get("accountId")
            .filter(|id| !id.is_null())
            .or_else(|| tokens.get("accountId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        Ok(match (account_id, access_token) {
            (Some(account_id), Some(access_token)) => Some(EpicCredential {
                account_id: account_id.to_string(),
                access_token: access_token.to_string(),
            }),
            _ => None,
        })
    }

    /// Whether an Epic account is signed in to PlayOut (stored; whether Epic still accepts it is not checked).
    pub fn epic_signed_in(&self) -> bool {
        self.has(StoreSourceId::Epic)
            && !self.disposed()
            && self.inner.token_store.has(StoreSourceId::Epic)
    }

    pub async fn sign_in(&self, source: StoreSourceId) -> anyhow::Result<AccountStatus> {
        let a = self.account(source)?;
        if !a.supported() {
            return Err(anyhow::anyhow!(a.reason().unwrap_or_else(|| t_main(
                "mainAccounts.accountsUnsupported",
                Some(&translate_vars! { "store" => a.store_name() }),
            ))));
        }
        if self.inner.auth_windows.is_open() {
            return Err(anyhow::anyhow!(tr("mainAccounts.signIn.windowOpen")));
        }
        let ctx = self.context(source);
        let visible = self.inner.auth_windows.visible(source, &a.store_name());
        let tokens = match a.sign_in(&*visible, &ctx).await {
            Ok(tokens) => tokens,
            Err(err) => {
                let message = describe_error(&err);
                self.log()
                    .error(format!("{source}: sign-in failed: {message}"));
                let text = t_main(
                    "mainAccounts.signIn.failed",
                    Some(&translate_vars! { "error" => message.as_str() }),
                );
                self.set_error(source, text.clone(), None);
                self.emit_changed().await;
                return Err(err.context(text));
            }
        };
        let Some(tokens) = tokens else {
            self.log().info(format!(
                "{source}: sign-in window closed without a credential"
            ));
            return Ok(self.status(source, &a).await);
        };
        self.inner.state.lock().errors.remove(&source);
        self.cancel_retry(source);
        // A new sign-in starts a new generation: an import fenced by an earlier sign-out stays fenced.
        {
            let _writing = self.inner.credential_writes.lock().await;
            self.next_generation(source);
            self.inner.token_store.set(source, &tokens).await?;
        }
        // Whoever was signed in before (an expired session, the Settings key, another account): its data goes, and
        // the import below refills it for this account.
        self.signed_out(source);
        let display_name = match a.display_name(&tokens, &ctx).await {
            Ok(display_name) => display_name,
            Err(err) => {
                self.log().debug(format!(
                    "{source}: display name lookup failed: {}",
                    describe_error(&err)
                ));
                None
            }
        };
        self.inner.token_store.set_meta(
            source,
            AccountMeta {
                display_name: display_name.clone(),
                ..AccountMeta::default()
            },
        );
        self.inner.token_store.flush().await;
        self.log().info(format!(
            "{source}: signed in{}",
            match display_name.as_deref().filter(|name| !name.is_empty()) {
                Some(name) => format!(" as {name}"),
                None => String::new(),
            }
        ));
        self.emit_changed().await;
        // `void importOwned([source])`: started now, awaited by nobody. In TS the import had marked the store as
        // importing by the time the row was read; here it is a task that may not have run yet (or may have ended
        // already), so the row is read first and says so itself.
        let mut row = self.status(source, &a).await;
        row.importing = true;
        let _ = self.start_import(source, false);
        Ok(row)
    }

    pub async fn sign_out(&self, source: StoreSourceId) -> anyhow::Result<AccountStatus> {
        let a = self.account(source)?;
        // The Steam API key lives in Settings > Metadata, not in the token store: there is nothing here to sign out
        // of, and removing the owned games would only last until the next import re-added them.
        let stored = self.inner.token_store.get(source).await;
        if stored.is_none()
            && self
                .tokens_for(source)
                .await
                .is_some_and(|tokens| tokens.kind == "apikey")
        {
            return Err(anyhow::anyhow!(api_key_sign_out_message()));
        }
        // Fence the import that may be running for this store (startup, post-scan or Import click): it must not
        // write the credential or the owned list back when its refresh returns. Hidden loaders on the partition
        // close first so none of them repopulates the cookies after the clear.
        let generation = {
            let _writing = self.inner.credential_writes.lock().await;
            let generation = self.next_generation(source);
            self.inner.auth_windows.close_hidden(source);
            self.forget(source);
            generation
        };
        self.signed_out(source);
        let running = self
            .inner
            .state
            .lock()
            .inflight
            .get(&source)
            .map(|(_, running)| running.clone());
        if let Some(running) = running {
            running.await;
            // PORT-NOTE: added. On another thread the import may have been past its last check when the generation
            // moved, and have left its bookkeeping (last import, error, retry) behind. A new sign-in made meanwhile
            // is not touched.
            let _writing = self.inner.credential_writes.lock().await;
            if self.generation_of(source) == generation {
                self.forget(source);
            }
        }
        if let Err(err) = (self.inner.clear_partition)(partition_for(source)).await {
            self.log().warn(format!(
                "{source}: clearing the sign-in partition failed: {}",
                describe_error(&err)
            ));
        }
        if self.tokens_for(source).await.is_none() {
            let merge = self.inner.library.merge_owned(
                source,
                &[],
                MergeOwnedOptions {
                    keep_ids: Some(self.tracked_installs()),
                },
            );
            self.log().info(format!(
                "{source}: signed out; {} owned-only game(s) removed",
                merge.removed
            ));
        } else {
            // The web credential is gone but the API key from Settings still signs the account in; the games stay.
            self.log().info(format!(
                "{source}: web sign-in removed; {} stays signed in through the API key",
                a.store_name()
            ));
        }
        self.inner.token_store.flush().await;
        self.emit_changed().await;
        Ok(self.status(source, &a).await)
    }

    /// The app ids (games and DLC) the Steam account signed in to PlayOut owns, read from the store with its cookie
    /// session on the hidden Steam window; `None` when Steam is signed out, signed in with an API key only, or the
    /// store did not answer (ownership unknown).
    pub async fn steam_owned_apps(&self) -> Option<HashSet<i64>> {
        let source = StoreSourceId::Steam;
        if !self.has(source) || self.disposed() {
            return None;
        }
        let tokens = self.tokens_for(source).await?;
        if tokens.kind != "web" {
            return None;
        }
        let hidden = self.inner.auth_windows.hidden(source);
        match load_json_via_window::<Value>(&*hidden, STEAM_USERDATA_URL, Some("Steam")).await {
            Ok(data) => parse_owned_apps(&data.unwrap_or(Value::Null)),
            Err(err) => {
                self.log().debug(format!(
                    "steam: owned apps not read: {}",
                    describe_error(&err)
                ));
                None
            }
        }
    }

    /// `install_spec` of the store, with the client info the caller detected. Fails for a store without a module.
    pub fn install_spec(
        &self,
        game: &Game,
        client: &ClientInfo,
    ) -> anyhow::Result<Option<InstallSpec>> {
        match game.source.as_store() {
            // 'manual' and 'rom'.
            None => Ok(None),
            Some(source) => Ok(self.account(source)?.install_spec(game, client)),
        }
    }

    pub fn install_error(&self, game: &Game, client: &ClientInfo) -> anyhow::Result<String> {
        let Some(source) = game.source.as_store() else {
            return Ok(tr("mainAccounts.install.notFromStore"));
        };
        let a = self.account(source)?;
        Ok(a.install_error(game, client).unwrap_or_else(|| {
            t_main(
                "mainAccounts.install.cannotInstall",
                Some(&translate_vars! { "store" => a.store_name() }),
            )
        }))
    }

    pub async fn dispose(&self) {
        let sources: Vec<StoreSourceId> = {
            let mut state = self.inner.state.lock();
            state.disposed = true;
            state.retry_timers.keys().copied().collect()
        };
        for source in sources {
            self.cancel_retry(source);
        }
        self.inner.auth_windows.close_all();
        self.inner.token_store.flush().await;
    }
}
