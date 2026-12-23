// The IGDB login's refusal memory: Twitch answered the token request with "invalid client" / "invalid client secret"
// (a secret regenerated or an application deleted at dev.twitch.tv). Until the credentials change, or Settings'
// check says they work, no IGDB user (the scraper, review scores, the cover lane's external-id lookups) asks Twitch
// again with them: each gets an immediate "login rejected" error instead of thousands of failing requests.
//
// Remembered by a hash of the client ID and secret (never the secret itself), in memory and in
// userData/igdb-login.json, so Settings › Metadata still shows the refusal after a restart. The same file keeps the
// hash of the last credentials Twitch gave a token for (`accepted`, and when: `acceptedAt`) and the last few pairs
// Twitch refused (`dead`): the paired PCs' IGDB login sync (streaming/igdb_login_sync.rs) tells the other PCs whether
// this PC's login works without asking Twitch again, and never takes a pair this PC saw refused. Unlike the refusal
// above, `dead` outlives a change of the credentials (an old secret stays dead after the user or the sync replaced
// it); only a token for that very pair lifts it.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::logger::Logger;
use crate::util::text::js_trim;

pub const IGDB_LOGIN_FILE: &str = "igdb-login.json";

/// A hash of the credentials: tells two pairs apart, gives nothing away.
pub fn igdb_login_key(client_id: &str, client_secret: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(format!(
        "playout-igdb-login\n{}\n{}",
        js_trim(client_id),
        js_trim(client_secret)
    ));
    hex::encode(hash.finalize())
}

/// What this PC knows of a pair of credentials: Twitch gave a token for them, refused them, or neither yet.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IgdbLoginStatus {
    #[serde(rename = "works")]
    Works,
    #[serde(rename = "rejected")]
    Rejected,
    #[serde(rename = "unknown")]
    Unknown,
}

impl IgdbLoginStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            IgdbLoginStatus::Works => "works",
            IgdbLoginStatus::Rejected => "rejected",
            IgdbLoginStatus::Unknown => "unknown",
        }
    }
}

impl FromStr for IgdbLoginStatus {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "works" => Ok(IgdbLoginStatus::Works),
            "rejected" => Ok(IgdbLoginStatus::Rejected),
            "unknown" => Ok(IgdbLoginStatus::Unknown),
            other => Err(anyhow::anyhow!("unknown IGDB login status: {other}")),
        }
    }
}

impl std::fmt::Display for IgdbLoginStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Refused pairs remembered for the sync (the newest first).
pub const IGDB_DEAD_LOGINS_KEPT: usize = 8;
/// How long a token counts as proof that a pair works. Older, the pair is 'unknown' again: IGDB scores are read once,
/// so a PC can go weeks without asking Twitch, and its secret may have been replaced on another PC meanwhile.
pub const IGDB_WORKS_FRESH_MS: i64 = 24 * 60 * 60 * 1000;
/// A token for the pair already known to work is written again once the last written one is this old.
const ACCEPTED_REWRITE_MS: i64 = 60 * 60 * 1000;

/// The clock of an [`IgdbLogin`] (ms since the epoch).
pub type IgdbLoginClock = Arc<dyn Fn() -> i64 + Send + Sync>;

type Listener = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    rejected: Option<String>,
    /// The credentials Twitch last gave a token for, and when (ms; 0 unknown).
    accepted: Option<String>,
    accepted_at: i64,
    /// The pairs Twitch refused (newest first): kept across credential changes, lifted only by a token for the pair.
    dead: Vec<String>,
    file: Option<PathBuf>,
    log: Option<Logger>,
    listeners: Vec<(u64, Listener)>,
    next_listener: u64,
}

/// The refusal memory (TS: the `IgdbLogin` interface and the one object `createIgdbLogin` makes for it). A handle:
/// clones share the state.
#[derive(Clone)]
pub struct IgdbLogin {
    state: Arc<Mutex<State>>,
    clock: IgdbLoginClock,
}

fn is_hash(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn persist(state: &State) {
    let Some(file) = &state.file else { return };
    let saved = (|| -> std::io::Result<()> {
        if state.rejected.is_none() && state.accepted.is_none() && state.dead.is_empty() {
            // `rmSync(file, { force: true })`: a file that is not there is no failure.
            return match std::fs::remove_file(file) {
                Err(err) if !crate::util::fs::is_missing(&err) => Err(err),
                _ => Ok(()),
            };
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = file.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut record = Map::new();
        if let Some(rejected) = &state.rejected {
            record.insert("rejected".to_string(), Value::from(rejected.clone()));
        }
        if let Some(accepted) = &state.accepted {
            record.insert("accepted".to_string(), Value::from(accepted.clone()));
            record.insert("acceptedAt".to_string(), Value::from(state.accepted_at));
        }
        if !state.dead.is_empty() {
            record.insert("dead".to_string(), Value::from(state.dead.clone()));
        }
        std::fs::write(&tmp, Value::Object(record).to_string())?;
        std::fs::rename(&tmp, file)
    })();
    if let Err(err) = saved {
        if let Some(log) = &state.log {
            log.warn_with("saving the IGDB login state failed", err);
        }
    }
}

/// Remember a refused pair for the sync; true when that changed the list.
fn mark_dead(state: &mut State, key: &str) -> bool {
    if state.dead.first().map(String::as_str) == Some(key) {
        return false;
    }
    let mut dead = vec![key.to_string()];
    dead.extend(state.dead.iter().filter(|k| k.as_str() != key).cloned());
    dead.truncate(IGDB_DEAD_LOGINS_KEPT);
    state.dead = dead;
    true
}

impl IgdbLogin {
    /// Save the state and tell the listeners. Called with the state's lock released: a listener asks the state.
    fn changed(&self) {
        let (listeners, log) = {
            let state = self.state.lock();
            persist(&state);
            (
                state
                    .listeners
                    .iter()
                    .map(|(_, listener)| listener.clone())
                    .collect::<Vec<_>>(),
                state.log.clone(),
            )
        };
        for listener in listeners {
            // A failing listener stops none of the others.
            if crate::main_process::catch_panic(|| listener()).is_err() {
                if let Some(log) = &log {
                    log.warn("an IGDB login listener failed");
                }
            }
        }
    }

    /// Whether Twitch refused exactly these credentials.
    pub fn is_rejected(&self, client_id: &str, client_secret: &str) -> bool {
        let state = self.state.lock();
        match &state.rejected {
            Some(rejected) => *rejected == igdb_login_key(client_id, client_secret),
            None => false,
        }
    }

    /// Twitch refused these credentials; true when that is news (they were not refused already).
    pub fn reject(&self, client_id: &str, client_secret: &str) -> bool {
        let key = igdb_login_key(client_id, client_secret);
        {
            let mut state = self.state.lock();
            let list_changed = mark_dead(&mut state, &key);
            let was_accepted = state.accepted.as_deref() == Some(key.as_str());
            if was_accepted {
                state.accepted = None;
                state.accepted_at = 0;
            }
            if state.rejected.as_deref() == Some(key.as_str()) {
                if list_changed || was_accepted {
                    persist(&state);
                }
                return false;
            }
            state.rejected = Some(key);
        }
        self.changed();
        true
    }

    /// These credentials work (a token, or Settings' check): they are remembered as working, and a refusal of them
    /// is lifted; true when there was one.
    pub fn accept(&self, client_id: &str, client_secret: &str) -> bool {
        let key = igdb_login_key(client_id, client_secret);
        let t = (self.clock)();
        {
            let mut state = self.state.lock();
            let was_dead = state.dead.contains(&key);
            if was_dead {
                state.dead.retain(|k| *k != key);
            }
            if state.rejected.as_deref() != Some(key.as_str()) {
                // No refusal lifted (no listener call): only remembered as working, written when that is news (a new
                // pair, a pair no longer dead, or a proof an hour old renewed).
                if state.accepted.as_deref() != Some(key.as_str())
                    || was_dead
                    || t - state.accepted_at >= ACCEPTED_REWRITE_MS
                {
                    state.accepted = Some(key);
                    state.accepted_at = t;
                    persist(&state);
                }
                return false;
            }
            state.rejected = None;
            state.accepted = Some(key);
            state.accepted_at = t;
        }
        self.changed();
        true
    }

    /// Whether Twitch gave a token for exactly these credentials within IGDB_WORKS_FRESH_MS ('works'), refused them
    /// (the current refusal, or one of the last refused pairs even after the credentials changed: 'rejected'), or
    /// neither.
    pub fn status(&self, client_id: &str, client_secret: &str) -> IgdbLoginStatus {
        let key = igdb_login_key(client_id, client_secret);
        let state = self.state.lock();
        if state.rejected.as_deref() == Some(key.as_str()) || state.dead.contains(&key) {
            return IgdbLoginStatus::Rejected;
        }
        // A token proves the pair works only for a while (another PC may have made a new secret since).
        if state.accepted.as_deref() == Some(key.as_str())
            && (self.clock)() - state.accepted_at < IGDB_WORKS_FRESH_MS
        {
            IgdbLoginStatus::Works
        } else {
            IgdbLoginStatus::Unknown
        }
    }

    /// The credentials changed: any refusal is lifted; true when there was one. The dead pairs stay dead.
    pub fn clear(&self) -> bool {
        {
            let mut state = self.state.lock();
            if state.rejected.is_none() {
                return false;
            }
            state.rejected = None;
        }
        self.changed();
        true
    }

    /// Called after every change of the refusal (recorded or lifted). Returns the unsubscribe.
    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        let id = {
            let mut state = self.state.lock();
            let id = state.next_listener;
            state.next_listener += 1;
            state.listeners.push((id, Arc::new(listener)));
            id
        };
        let state = Arc::downgrade(&self.state);
        Box::new(move || {
            if let Some(state) = state.upgrade() {
                state.lock().listeners.retain(|(other, _)| *other != id);
            }
        })
    }

    /// Read the state of the last run from `file` and keep it there from now on.
    pub fn attach(&self, file: impl AsRef<Path>, log: impl Into<Option<Logger>>) {
        let path = file.as_ref().to_path_buf();
        let mut state = self.state.lock();
        state.file = Some(path.clone());
        state.log = log.into();
        // No file (nothing was refused) or an unreadable one: nothing is refused.
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else {
            return;
        };
        // Only what was recorded before this run's first token answer: an answer from this run is newer.
        if state.rejected.is_some() || state.accepted.is_some() || !state.dead.is_empty() {
            return;
        }
        if let Some(rejected) = is_hash(parsed.get("rejected")) {
            state.rejected = Some(rejected.to_string());
        }
        if let Some(list) = parsed.get("dead").and_then(Value::as_array) {
            let mut dead: Vec<String> = Vec::new();
            for key in list.iter().filter_map(|value| is_hash(Some(value))) {
                if !dead.iter().any(|known| known == key) {
                    dead.push(key.to_string());
                }
            }
            dead.truncate(IGDB_DEAD_LOGINS_KEPT);
            state.dead = dead;
        }
        // A file from before `dead`: its refusal is the one dead pair known.
        if let Some(rejected) = state.rejected.clone() {
            if !state.dead.contains(&rejected) {
                state.dead.insert(0, rejected);
                state.dead.truncate(IGDB_DEAD_LOGINS_KEPT);
            }
        }
        if let Some(accepted) = is_hash(parsed.get("accepted")) {
            if !state.dead.iter().any(|key| key == accepted) {
                state.accepted = Some(accepted.to_string());
                // No time (a file from before it): no proof until the next token.
                let at = parsed
                    .get("acceptedAt")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                state.accepted_at = if at.is_finite() && at > 0.0 {
                    at as i64
                } else {
                    0
                };
            }
        }
    }
}

/// `clock`: the time in ms (default: now).
pub fn create_igdb_login(clock: Option<IgdbLoginClock>) -> IgdbLogin {
    IgdbLogin {
        state: Arc::new(Mutex::new(State::default())),
        clock: clock.unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
    }
}

/// How long the IGDB credentials must stay unchanged before the review scores are read with them. Settings saves
/// the Client ID and the Client Secret one field at a time, so without the wait a half-entered pair (the new ID
/// with the old secret) would be sent to Twitch, refused, and use up the run's one "IGDB rejected your login" toast.
pub const IGDB_CREDENTIALS_SETTLE_MS: u64 = 3000;

/// What [`when_credentials_settle`] returns.
pub struct CredentialsSettle {
    action: Arc<dyn Fn() + Send + Sync>,
    delay_ms: u64,
    /// The number of the wait in progress: a wait that is no longer the newest does nothing when it ends.
    generation: Arc<AtomicU64>,
    timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl CredentialsSettle {
    /// The credentials changed: the wait starts again.
    pub fn changed(&self) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut timer = self.timer.lock();
        if let Some(previous) = timer.take() {
            previous.abort();
        }
        let current = self.generation.clone();
        let action = self.action.clone();
        let fire = move || {
            if current.load(Ordering::SeqCst) == generation {
                action();
            }
        };
        let delay = Duration::from_millis(self.delay_ms);
        // The wait keeps nothing alive (`timer.unref()`): a task of the runtime, or a detached thread when the call
        // comes from outside one.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                *timer = Some(runtime.spawn(async move {
                    tokio::time::sleep(delay).await;
                    fire();
                }));
            }
            Err(_) => {
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    fire();
                });
            }
        }
    }

    pub fn dispose(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(timer) = self.timer.lock().take() {
            timer.abort();
        }
    }
}

/// Runs `action` once the calls to the returned value's `changed` have stopped for `delay_ms` (default
/// IGDB_CREDENTIALS_SETTLE_MS).
pub fn when_credentials_settle(
    action: impl Fn() + Send + Sync + 'static,
    delay_ms: impl Into<Option<u64>>,
) -> CredentialsSettle {
    CredentialsSettle {
        action: Arc::new(action),
        delay_ms: delay_ms.into().unwrap_or(IGDB_CREDENTIALS_SETTLE_MS),
        generation: Arc::new(AtomicU64::new(0)),
        timer: Mutex::new(None),
    }
}

/// The app's one IGDB login state, shared by every IGDB user (igdb.rs's `IGDB_SCRAPER`).
pub static IGDB_LOGIN: LazyLock<IgdbLogin> = LazyLock::new(|| create_igdb_login(None));
