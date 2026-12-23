// The overlay's Friends tab (docs/home-overlay.md, "Friends"): the user's Steam friends and what they are playing,
// from the Steam Web API with the key and SteamID64 of Settings › Metadata (settings.scrapers.steam). No sign-in of
// any kind: ISteamUser/GetFriendList lists the friends (the list must be public: Steam answers 401 otherwise), then
// ISteamUser/GetPlayerSummaries (100 ids per call) gives each one's name, picture, status and game.
//
// Read only while the Friends tab is open (the overlay asks on open and every 60 s while it stays open); an answer is
// kept for 30 s so switching tabs is instant. Nothing here polls. The key is never logged: errors are logged by their
// HTTP status only, and every URL that reaches an error message is masked by scrapers/http.rs.
//
// "Message" opens Steam's own chat with that friend (steam://friends/message/<id>), after closing the overlay.

use std::sync::{Arc, LazyLock};

use anyhow::Result;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexSet;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::friends::{
    friends_error_text, steam_chat_uri, FriendPresence, FriendsError, FriendsErrorCode,
    SteamFriend, SteamFriendsStatus, STEAM_ID64,
};
use playout_shared::i18n::core::{Translate, TranslateVars};
use playout_shared::types::Settings;

use crate::i18n::t_main;
use crate::logger::Logger;
use crate::scrapers::http::{build_url, http_json, HttpError, HttpOptions, Limiter};
use crate::scrapers::steam_store::{WEB_API, WEB_API_LIMITER};
use crate::util::text::js_trim;

/// Steam ids per GetPlayerSummaries call (Steam's own limit).
pub const SUMMARY_BATCH: usize = 100;
/// How long an answer is served again without asking Steam (ms).
pub const FRIENDS_CACHE_MS: i64 = 30_000;

/// The Web API's shared token bucket, as the limiter of a request (TS: `limiter: webApiLimiter`).
struct WebApiLimiter;

#[async_trait::async_trait]
impl Limiter for WebApiLimiter {
    async fn take(&self) {
        WEB_API_LIMITER.take().await;
    }
}

/// The options of every request here (TS: `REQUEST`).
fn request() -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(15_000),
        retries: Some(1),
        limiter: Some(Arc::new(WebApiLimiter) as Arc<dyn Limiter>),
        ..Default::default()
    }
}

/// Hosts Steam serves avatars from; any other picture URL (or plain http) is dropped. Of Akamai's
/// shared akamaihd.net only Steam's own legacy host counts, not any Akamai customer's.
static AVATAR_HOSTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:.+\.)?(?:steamstatic\.com|steamcommunity\.com|steampowered\.com)|steamcdn-a\.akamaihd\.net)$",
    )
    .expect("static regex")
});

/// Steam's personastate: 0 Offline, 1 Online, 2 Busy, 3 Away, 4 Snooze, 5 Looking to trade, 6 Looking to play.
const PRESENCES: [FriendPresence; 7] = [
    FriendPresence::Offline,
    FriendPresence::Online,
    FriendPresence::Busy,
    FriendPresence::Away,
    FriendPresence::Snooze,
    FriendPresence::Trade,
    FriendPresence::Play,
];

/// The API key and SteamID64 from Settings › Metadata, when both are set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteamKey {
    pub key: String,
    pub steam_id64: String,
}

pub fn steam_key_of(settings: &Settings) -> Option<SteamKey> {
    let steam = &settings.scrapers.steam;
    let key = js_trim(&steam.api_key);
    let steam_id64 = js_trim(&steam.steam_id64);
    if key.is_empty() || !STEAM_ID64.is_match(steam_id64) {
        return None;
    }
    Some(SteamKey {
        key: key.to_string(),
        steam_id64: steam_id64.to_string(),
    })
}

// --- JavaScript's conversions of a JSON value --------------------------------------------

static NULL: Value = Value::Null;

/// `row?.name`: the member of an object; anything else (and a missing member) reads as null.
fn member<'a>(row: &'a Value, name: &str) -> &'a Value {
    row.as_object().and_then(|o| o.get(name)).unwrap_or(&NULL)
}

static DECIMAL_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("static regex")
});

/// JavaScript's `Number(text)`: white space around it ignored, '' is 0, decimal, hex (0x), octal (0o) and binary
/// (0b) literals and "Infinity"; anything else is NaN.
fn js_number_of_text(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefixes, radix) in [
        (["0x", "0X"], 16u32),
        (["0o", "0O"], 8u32),
        (["0b", "0B"], 2u32),
    ] {
        for prefix in prefixes {
            if let Some(digits) = t.strip_prefix(prefix) {
                if digits.is_empty() {
                    return f64::NAN;
                }
                let mut n = 0f64;
                for c in digits.chars() {
                    match c.to_digit(radix) {
                        Some(d) => n = n * f64::from(radix) + f64::from(d),
                        None => return f64::NAN,
                    }
                }
                return n;
            }
        }
    }
    if !DECIMAL_LITERAL.is_match(t) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// JavaScript's `String(number)`.
fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    let abs = n.abs();
    if (1e-6..1e21).contains(&abs) {
        // Rust prints the shortest digits that read back the same, without an exponent: what JS prints here.
        return format!("{n}");
    }
    // 1e21 and up, and under 1e-6: JS writes an exponent with its sign ('1e+21', '1.5e-7').
    let text = format!("{n:e}");
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => {
            format!("{mantissa}e+{exponent}")
        }
        _ => text,
    }
}

/// JavaScript's `String(value)` of a JSON value.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // Array.prototype.join: null members are empty.
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JavaScript's `Number(value)` of a JSON value (a missing member is null here: 0 where JS says NaN, and every
/// caller treats the two alike).
fn js_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => js_number_of_text(s),
        Value::Array(_) => js_number_of_text(&js_string(value)),
        Value::Object(_) => f64::NAN,
    }
}

/// Steam's personastate as a word; an unknown or missing value counts as offline.
pub fn presence_of(state: &Value) -> FriendPresence {
    let n = js_number(state);
    if n.is_finite() && n.fract() == 0.0 && n >= 0.0 && n < PRESENCES.len() as f64 {
        PRESENCES[n as usize]
    } else {
        FriendPresence::Offline
    }
}

/// An avatar URL only when it is https on Steam's CDN.
pub fn safe_avatar(url: &Value) -> Option<String> {
    let text = url.as_str().filter(|s| !s.is_empty())?;
    let parsed = url::Url::parse(text).ok()?;
    if parsed.scheme() == "https" && AVATAR_HOSTS.is_match(parsed.host_str().unwrap_or("")) {
        Some(parsed.to_string())
    } else {
        None
    }
}

/// The friends' SteamID64s from GetFriendList's answer (each once, friends only).
pub fn parse_friend_list(body: &Value) -> Vec<String> {
    let Some(rows) = member(member(body, "friendslist"), "friends").as_array() else {
        return Vec::new();
    };
    let mut out: IndexSet<String> = IndexSet::new();
    for row in rows {
        let id = match member(row, "steamid") {
            Value::String(s) => js_trim(s).to_string(),
            Value::Null => String::new(),
            other => js_string(other),
        };
        if !STEAM_ID64.is_match(&id) {
            continue;
        }
        // Absent counts as a friend; anything present must say 'friend'.
        match row.as_object().and_then(|o| o.get("relationship")) {
            None => {}
            Some(Value::String(s)) if s == "friend" => {}
            Some(_) => continue,
        }
        out.insert(id);
    }
    out.into_iter().collect()
}

fn text(value: &Value) -> &str {
    value.as_str().map(js_trim).unwrap_or("")
}

/// The friends GetPlayerSummaries describes. A game counts only while the friend is online.
pub fn parse_player_summaries(body: &Value) -> Vec<SteamFriend> {
    let Some(rows) = member(member(body, "response"), "players").as_array() else {
        return Vec::new();
    };
    let mut out: Vec<SteamFriend> = Vec::new();
    for row in rows {
        let steam_id = text(member(row, "steamid")).to_string();
        if !STEAM_ID64.is_match(&steam_id) {
            continue;
        }
        let presence = presence_of(member(row, "personastate"));
        let name = text(member(row, "personaname"));
        let mut friend = SteamFriend {
            name: if name.is_empty() {
                steam_id.clone()
            } else {
                name.to_string()
            },
            steam_id,
            avatar_url: None,
            presence,
            game: None,
            game_id: None,
            last_online_at: None,
        };
        friend.avatar_url = safe_avatar(member(row, "avatarmedium"))
            .or_else(|| safe_avatar(member(row, "avatarfull")))
            .or_else(|| safe_avatar(member(row, "avatar")));
        let raw_game_id = member(row, "gameid");
        let mut game_id = text(raw_game_id).to_string();
        if game_id.is_empty() && raw_game_id.is_number() {
            game_id = js_string(raw_game_id);
        }
        let game = text(member(row, "gameextrainfo"));
        if presence != FriendPresence::Offline && (!game.is_empty() || !game_id.is_empty()) {
            friend.game = Some(if game.is_empty() {
                t_main("mainApp.friends.inGame", None)
            } else {
                game.to_string()
            });
            if !game_id.is_empty() {
                friend.game_id = Some(game_id);
            }
        }
        let logoff = js_number(member(row, "lastlogoff"));
        if logoff.is_finite() && logoff > 0.0 {
            // PORT-NOTE: a whole number of milliseconds (the field is an i64); Steam sends whole seconds.
            friend.last_online_at = Some((logoff * 1000.0) as i64);
        }
        out.push(friend);
    }
    out
}

/// Reads one Steam Web API URL as JSON (rate-limited; injectable for tests).
pub type GetJson = Arc<dyn Fn(String) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

fn default_get_json() -> GetJson {
    Arc::new(|url: String| {
        async move {
            http_json::<Value>(&url, None, Some(request()))
                .await
                .map_err(anyhow::Error::from)
        }
        .boxed()
    })
}

/// Every friend with their summary, SUMMARY_BATCH ids per GetPlayerSummaries call. Fails with what the HTTP layer
/// fails with.
pub async fn fetch_steam_friends(
    credential: &SteamKey,
    get_json: Option<GetJson>,
) -> Result<Vec<SteamFriend>> {
    let get_json = get_json.unwrap_or_else(default_get_json);
    let ids = parse_friend_list(
        &get_json(build_url(
            &format!("{WEB_API}/ISteamUser/GetFriendList/v1/"),
            &[
                ("key", (&credential.key).into()),
                ("steamid", (&credential.steam_id64).into()),
                ("relationship", "friend".into()),
            ],
        )?)
        .await?,
    );
    let mut friends: Vec<SteamFriend> = Vec::new();
    for batch in ids.chunks(SUMMARY_BATCH) {
        let body = get_json(build_url(
            &format!("{WEB_API}/ISteamUser/GetPlayerSummaries/v2/"),
            &[
                ("key", (&credential.key).into()),
                ("steamids", batch.join(",").into()),
            ],
        )?)
        .await?;
        friends.extend(parse_player_summaries(&body));
    }
    Ok(friends)
}

/// What went wrong, as one of the tab's messages: 401 is a private list, 403 a refused key, anything else the network.
pub fn friends_error_code(err: &anyhow::Error) -> FriendsErrorCode {
    if let Some(http) = err.downcast_ref::<HttpError>() {
        let status = http.status as i64;
        if status == 401 {
            return FriendsErrorCode::Private;
        }
        if status == 403 {
            return FriendsErrorCode::KeyRefused;
        }
    }
    FriendsErrorCode::Network
}

/// Only the status or the error's kind: never a message or URL that could carry the key.
fn describe_failure(err: &anyhow::Error) -> String {
    if let Some(http) = err.downcast_ref::<HttpError>() {
        let status = http.status as i64;
        return if status != 0 {
            format!("HTTP {status}")
        } else {
            "no answer".to_string()
        };
    }
    // PORT-NOTE: the TS logged the error's class name ('TypeError', 'AbortError'); a Rust error carries no such
    // name, and its text could hold a URL, so only the fact is logged. TS's 'unknown error' (a thrown non-Error)
    // cannot happen here.
    "Error".to_string()
}

/// `tMain`, as the translator the shared texts take.
fn main_translate() -> Translate {
    Arc::new(|key: &str, vars: Option<&TranslateVars>| t_main(key, vars))
}

fn error_of(code: FriendsErrorCode) -> FriendsError {
    FriendsError {
        code,
        message: friends_error_text(code, &main_translate()),
    }
}

pub struct FriendsServiceDeps {
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    pub log: Logger,
    /// Close the overlay before Steam's window opens (OverlaySuite.closeForOutsideWindow).
    pub close_overlay: Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>,
    /// shell.openExternal.
    pub open_external: Arc<dyn Fn(String) -> BoxFuture<'static, Result<()>> + Send + Sync>,
    pub get_json: Option<GetJson>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// The options of [`FriendsService::list`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListOptions {
    pub refresh: Option<bool>,
}

type SharedStatus = Shared<BoxFuture<'static, Arc<SteamFriendsStatus>>>;

struct Cache {
    credential: String,
    status: Arc<SteamFriendsStatus>,
    at: i64,
}

struct LastGood {
    credential: String,
    status: Arc<SteamFriendsStatus>,
}

struct Pending {
    credential: String,
    /// Tells this request from a later one (TS compared the promises).
    id: u64,
    promise: SharedStatus,
}

#[derive(Default)]
struct State {
    /// The last answer, the credential it was read with and when it was read (kept in memory only).
    /// `at` is the cache's own time: an answer kept from an earlier read under a network error carries
    /// that read's older fetched_at, which would otherwise make the cache never apply while Steam is down.
    cache: Option<Cache>,
    /// The last answer that listed friends: shown again under an error, so a failed refresh keeps the list.
    last_good: Option<LastGood>,
    pending: Option<Pending>,
    next_pending_id: u64,
}

struct Inner {
    deps: FriendsServiceDeps,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    get_json: GetJson,
    state: Mutex<State>,
}

impl Inner {
    async fn read(self: Arc<Self>, credential: SteamKey, id: String) -> Arc<SteamFriendsStatus> {
        match fetch_steam_friends(&credential, Some(self.get_json.clone())).await {
            Ok(friends) => {
                let status = Arc::new(SteamFriendsStatus {
                    friends,
                    fetched_at: (self.now)(),
                    error: None,
                });
                self.state.lock().last_good = Some(LastGood {
                    credential: id,
                    status: status.clone(),
                });
                status
            }
            Err(err) => {
                let code = friends_error_code(&err);
                self.deps.log.warn(format!(
                    "friends: Steam friends list not read ({})",
                    describe_failure(&err)
                ));
                let error = error_of(code);
                // A network hiccup keeps the friends already shown; a private list or a refused key does not.
                if code == FriendsErrorCode::Network {
                    let kept = self
                        .state
                        .lock()
                        .last_good
                        .as_ref()
                        .filter(|good| good.credential == id)
                        .map(|good| good.status.clone());
                    if let Some(good) = kept {
                        return Arc::new(SteamFriendsStatus {
                            error: Some(error),
                            ..(*good).clone()
                        });
                    }
                }
                Arc::new(SteamFriendsStatus {
                    friends: Vec::new(),
                    fetched_at: (self.now)(),
                    error: Some(error),
                })
            }
        }
    }

    /// Start one read as a task of its own: like the TS promise it runs to its end and fills the cache even when
    /// every caller that waited for it has gone.
    fn start(self: &Arc<Self>, credential: SteamKey, id: String, pending_id: u64) -> SharedStatus {
        let inner = self.clone();
        let task = async move {
            let _clear = ClearPending {
                inner: &inner,
                id: pending_id,
            };
            let status = inner.clone().read(credential, id.clone()).await;
            let at = (inner.now)();
            inner.state.lock().cache = Some(Cache {
                credential: id,
                status: status.clone(),
                at,
            });
            status
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Outside a runtime the read advances as its callers are polled.
            return task.boxed().shared();
        };
        let handle = crate::main_process::spawn_awaited_on(&runtime, task);
        let inner = self.clone();
        async move {
            match handle.await {
                Ok(status) => status,
                // The task panicked or the runtime is shutting down: `list` still never fails.
                Err(_) => Arc::new(SteamFriendsStatus {
                    friends: Vec::new(),
                    fetched_at: (inner.now)(),
                    error: Some(error_of(FriendsErrorCode::Network)),
                }),
            }
        }
        .boxed()
        .shared()
    }
}

/// Clears the pending request when its read ends, however it ends (TS: `finally`).
struct ClearPending<'a> {
    inner: &'a Inner,
    id: u64,
}

impl Drop for ClearPending<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        if state.pending.as_ref().is_some_and(|p| p.id == self.id) {
            state.pending = None;
        }
    }
}

pub struct FriendsService {
    inner: Arc<Inner>,
}

impl FriendsService {
    /// The friends list: the cached answer when it is under FRIENDS_CACHE_MS old, unless `refresh`. Never fails.
    pub async fn list(&self, options: Option<ListOptions>) -> SteamFriendsStatus {
        (*self.list_shared(options).await).clone()
    }

    /// [`FriendsService::list`] without the copy: calls served by one answer get the same `Arc`.
    pub async fn list_shared(&self, options: Option<ListOptions>) -> Arc<SteamFriendsStatus> {
        let inner = &self.inner;
        let refresh = options.unwrap_or_default().refresh.unwrap_or(false);
        let Some(credential) = steam_key_of(&(inner.deps.settings)()) else {
            {
                let mut state = inner.state.lock();
                state.cache = None;
                state.last_good = None;
            }
            return Arc::new(SteamFriendsStatus {
                friends: Vec::new(),
                fetched_at: (inner.now)(),
                error: Some(error_of(FriendsErrorCode::NoCredentials)),
            });
        };
        let id = format!("{}\n{}", credential.steam_id64, credential.key);
        let now = (inner.now)();
        let promise = {
            let mut state = inner.state.lock();
            if !refresh {
                if let Some(cache) = state.cache.as_ref() {
                    if cache.credential == id && now - cache.at < FRIENDS_CACHE_MS {
                        return cache.status.clone();
                    }
                }
            }
            // One request at a time: a poll landing during a Refresh shares its answer.
            let shared = state
                .pending
                .as_ref()
                .filter(|p| p.credential == id)
                .map(|p| p.promise.clone());
            match shared {
                Some(promise) => promise,
                None => {
                    state.next_pending_id += 1;
                    let pending_id = state.next_pending_id;
                    let promise = inner.start(credential, id.clone(), pending_id);
                    let replaced = state.pending.replace(Pending {
                        credential: id,
                        id: pending_id,
                        promise: promise.clone(),
                    });
                    // Dropped after the lock: an unfinished read takes it to clear itself.
                    drop(state);
                    drop(replaced);
                    promise
                }
            }
        };
        promise.await
    }

    /// Open Steam's chat with one friend (a SteamID64 only), after closing the overlay.
    pub async fn message(&self, steam_id: &str) -> Result<()> {
        // Fails with 'Not a SteamID64' for anything else.
        let uri = steam_chat_uri(steam_id)?;
        let deps = &self.inner.deps;
        // Over a game the overlay would cover Steam's window (and a paused game would stay paused): close it first.
        if let Err(err) = (deps.close_overlay)().await {
            deps.log
                .warn_with("friends: closing the overlay failed", err);
        }
        (deps.open_external)(uri).await
    }
}

pub fn create_friends_service(mut deps: FriendsServiceDeps) -> FriendsService {
    let now = deps
        .now
        .take()
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let get_json = deps.get_json.take().unwrap_or_else(default_get_json);
    FriendsService {
        inner: Arc::new(Inner {
            deps,
            now,
            get_json,
            state: Mutex::new(State::default()),
        }),
    }
}
