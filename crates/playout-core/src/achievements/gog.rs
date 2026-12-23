// GOG achievements (the same requests GOG Galaxy makes): a game's Galaxy client id and secret from its public build
// manifest, a game-scoped token from GOG's token service with the signed-in account's refresh token, then the user's
// achievements of that game from gameplay.gog.com. Whether a game has achievements at all is checked against its public
// product page's features before PlayOut marks it as having none. Tokens are never logged or stored: the account's stay
// in the account store, the game tokens in memory only.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use playout_shared::types::{AchievementsInfo, AchievementsInfoListItem, AchievementsProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::scrapers::http::{HttpOptions, USER_AGENT};

use self::js::{https_url, js_date_parse, js_number, js_string, text, to_iso_string};
use self::transport::{BoxFut, Request, TakeFn};

fn builds_url(product_id: &str) -> String {
    format!(
        "https://content-system.gog.com/products/{}/os/windows/builds?generation=2",
        js::encode_uri_component(product_id)
    )
}
fn product_url(product_id: &str) -> String {
    format!(
        "https://api.gog.com/v2/games/{}?locale=en-US",
        js::encode_uri_component(product_id)
    )
}
const TOKEN_URL: &str = "https://auth.gog.com/token";
fn achievements_url(client_id: &str, user_id: &str) -> String {
    format!(
        "https://gameplay.gog.com/clients/{}/users/{}/achievements",
        js::encode_uri_component(client_id),
        js::encode_uri_component(user_id)
    )
}

/// Whose request it is: a game page being opened goes before the background scan's.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GogPriority {
    #[serde(rename = "page")]
    Page,
    #[serde(rename = "scan")]
    Scan,
}

impl GogPriority {
    pub fn as_str(&self) -> &'static str {
        match self {
            GogPriority::Page => "page",
            GogPriority::Scan => "scan",
        }
    }
}

impl FromStr for GogPriority {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "page" => Ok(GogPriority::Page),
            "scan" => Ok(GogPriority::Scan),
            other => Err(anyhow::anyhow!("unknown GogPriority: {other}")),
        }
    }
}

/// What a [`PriorityPacer`] waits on before it lets a request go: the `take` of a `RateLimiter` (or of anything else
/// that paces requests).
pub type PacerLimiter = TakeFn;

struct PacerState {
    page: VecDeque<oneshot::Sender<()>>,
    scan: VecDeque<oneshot::Sender<()>>,
    draining: bool,
}

/// GOG publishes no number: about one request a second, shared by every GOG achievements request. The requests wait in
/// two queues and a page open's are served first, so an open page never waits behind the scan's queued requests. Epic's
/// achievements (epic.rs) pace theirs with an instance of their own.
pub struct PriorityPacer {
    state: Arc<Mutex<PacerState>>,
    limiter: PacerLimiter,
}

/// Clears `draining` when the drain task is dropped unfinished (its runtime shut down before it ran, or in the middle
/// of a wait): the next `take` starts a new one.
struct DrainingGuard {
    state: Arc<Mutex<PacerState>>,
    finished: bool,
}

impl Drop for DrainingGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.state.lock().draining = false;
        }
    }
}

impl PriorityPacer {
    // PORT-NOTE: TS takes `Pick<RateLimiter, 'take'>`; here it is the `take` itself as a closure, so the pacer does not
    // depend on how the limiter is typed (tests pass a recording closure).
    pub fn new(limiter: PacerLimiter) -> Self {
        PriorityPacer {
            state: Arc::new(Mutex::new(PacerState {
                page: VecDeque::new(),
                scan: VecDeque::new(),
                draining: false,
            })),
            limiter,
        }
    }

    /// Resolves when this request's turn has come. Must be called inside a tokio runtime.
    pub async fn take(&self, priority: GogPriority) {
        let (tx, rx) = oneshot::channel::<()>();
        let first = {
            let mut state = self.state.lock();
            if state.draining {
                match priority {
                    GogPriority::Page => state.page.push_back(tx),
                    GogPriority::Scan => state.scan.push_back(tx),
                }
                None
            } else {
                // Nothing is being served: this request is next right away, whatever comes in after it.
                state.draining = true;
                Some(tx)
            }
        };
        if let Some(first) = first {
            self.drain(first);
        }
        // The sender is only dropped unsent when the drain task's runtime went away: nothing to wait for then.
        let _ = rx.await;
    }

    fn drain(&self, first: oneshot::Sender<()>) {
        let limiter = Arc::clone(&self.limiter);
        // Made before the task, so it also covers a task that is dropped without having run at all.
        let mut guard = DrainingGuard {
            state: Arc::clone(&self.state),
            finished: false,
        };
        tokio::spawn(async move {
            let mut next = first;
            loop {
                limiter().await;
                let _ = next.send(());
                let mut s = guard.state.lock();
                let waiting = s.page.pop_front().or_else(|| s.scan.pop_front());
                match waiting {
                    Some(waiting) => next = waiting,
                    None => {
                        // Under the same lock as the pop, so a `take` that queues right now starts a new drain.
                        s.draining = false;
                        break;
                    }
                }
            }
            // Finished in order: `draining` is already cleared, and may be another drain's by now.
            guard.finished = true;
        });
    }
}

static PACER: LazyLock<PriorityPacer> =
    LazyLock::new(|| PriorityPacer::new(transport::rate_limiter(1.0, 2.0)));

fn request(priority: GogPriority, retries: u32) -> HttpOptions {
    transport::paced_options(
        20_000,
        retries,
        Some(Arc::new(move || -> BoxFut<()> {
            Box::pin(PACER.take(priority))
        })),
    )
}
/// Pages of one game's list read at most (a malformed page token must not loop).
const MAX_PAGES: usize = 50;
/// A game token is renewed this long before it expires.
const TOKEN_MARGIN_MS: i64 = 60_000;

/// The signed-in GOG account, as the achievements need it (never logged).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GogAccountCredential {
    pub user_id: String,
    pub refresh_token: String,
}

impl std::fmt::Debug for GogAccountCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never logged: the refresh token is masked.
        f.debug_struct("GogAccountCredential")
            .field("user_id", &self.user_id)
            .field("refresh_token", &"***")
            .finish()
    }
}

/// GOG refused the account's refresh token for the game (signed out elsewhere, or the session expired).
#[derive(Debug, Clone, Default, thiserror::Error)]
#[error("GOG refused the signed-in account")]
pub struct GogAuthError;

impl GogAuthError {
    pub fn new() -> Self {
        GogAuthError
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GogClient {
    pub client_id: String,
    pub client_secret: String,
}

/// The manifest is zlib-compressed JSON (older ones plain).
fn read_manifest(data: &[u8]) -> Option<Value> {
    let inflate = |b: &[u8]| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(b)
            .read_to_end(&mut out)
            .ok()?;
        Some(out)
    };
    let plain = |b: &[u8]| -> Option<Vec<u8>> { Some(b.to_vec()) };
    let decoders: [&dyn Fn(&[u8]) -> Option<Vec<u8>>; 2] = [&inflate, &plain];
    for decode in decoders {
        // Next decoder when this one fails.
        let Some(decoded) = decode(data) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&decoded)) else {
            continue;
        };
        return if parsed.is_object() || parsed.is_array() {
            Some(parsed)
        } else {
            None
        };
    }
    None
}

/// `value.name` of an answer. Reading it of `null` is an error, as in JavaScript: such an answer is GOG's failure, and
/// must not count as "has none".
fn field<'a>(value: &'a Value, name: &str) -> anyhow::Result<Option<&'a Value>> {
    if value.is_null() {
        anyhow::bail!("Cannot read properties of null (reading '{name}')");
    }
    Ok(value.get(name))
}

fn user_agent_headers() -> Vec<(&'static str, String)> {
    vec![("User-Agent", USER_AGENT.to_string())]
}

/// The game's Galaxy client (public, no login); `None` when it has no Galaxy build or no client id.
pub async fn gog_client_of(
    product_id: &str,
    priority: Option<GogPriority>,
) -> anyhow::Result<Option<GogClient>> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let builds = match transport::json(
        &builds_url(product_id),
        Request::get(user_agent_headers()),
        request(priority, 1),
    )
    .await
    {
        Ok(builds) => builds,
        Err(err) => {
            if transport::http_status(&err) == Some(404) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let mut link = None;
    match field(&builds, "items")? {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for b in items {
                link = field(b, "link")?
                    .and_then(Value::as_str)
                    .filter(|link| js::is_https(link));
                if link.is_some() {
                    break;
                }
            }
        }
        Some(_) => anyhow::bail!("builds.items?.find is not a function"),
    }
    let Some(link) = link else {
        return Ok(None);
    };
    let data = transport::bytes(
        link,
        Request::get(user_agent_headers()),
        request(priority, 1),
    )
    .await?;
    let manifest = read_manifest(&data);
    let client_id = manifest.as_ref().and_then(|m| m.get("clientId"));
    let client_secret = manifest.as_ref().and_then(|m| m.get("clientSecret"));
    let client_id = match client_id {
        Some(id @ (Value::String(_) | Value::Number(_))) => js_string(id),
        _ => return Ok(None),
    };
    let client_secret = match client_secret {
        Some(Value::String(secret)) if !secret.is_empty() => secret.clone(),
        _ => return Ok(None),
    };
    Ok(Some(GogClient {
        client_id,
        client_secret,
    }))
}

/// Whether the game's public product page lists achievements (no login): the second source a "no achievements" mark
/// needs. `None` when GOG does not know the product.
pub async fn gog_lists_achievements(
    product_id: &str,
    priority: Option<GogPriority>,
) -> anyhow::Result<Option<bool>> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let body = match transport::json(
        &product_url(product_id),
        Request::get(user_agent_headers()),
        request(priority, 1),
    )
    .await
    {
        Ok(body) => body,
        Err(err) => {
            if transport::http_status(&err) == Some(404) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let Some(features) = field(&body, "_embedded")?
        .and_then(|e| e.get("features"))
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };
    for f in features {
        if field(f, "id")?.and_then(Value::as_str) == Some("achievements") {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

struct GameToken {
    token: String,
    expires_at: i64,
    account: String,
}

/// Game tokens by client id, in memory only.
static GAME_TOKENS: LazyLock<Mutex<HashMap<String, GameToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The `error` code of an OAuth error answer ('invalid_grant', 'invalid_client', ...), when the body has one.
fn oauth_error(err: &anyhow::Error) -> Option<String> {
    let body = transport::http_body(err).unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(&body).ok()?;
    parsed
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The signed-in account, read anew each time it is asked for; `None`: signed out.
pub type GogAccountFn =
    Arc<dyn Fn() -> BoxFut<anyhow::Result<Option<GogAccountCredential>>> + Send + Sync>;

/// A token for the game's client, as Galaxy gets one: the account's refresh token exchanged with the game's client id
/// and secret (in a POST body: a refresh token must never be in a URL, which errors and logs carry). Nothing comes back
/// to the account: its own refresh token is left as it is, and the game token is kept in memory only.
///
/// The account is read when the request's turn in the queue has come, right before it goes out, so a refresh of the
/// account while it waited cannot make it send a refresh token that was replaced. Only an answer that refuses the
/// account itself (401, or `invalid_grant` for the newest refresh token, asked once more when it changed) is a
/// GogAuthError. Anything else GOG refuses (another 400 such as `invalid_client` for this game's client, or a 403) is
/// this game's failure only, thrown as the HttpError. `None`: signed out meanwhile.
pub async fn gog_game_token(
    client: &GogClient,
    account: &GogAccountFn,
    priority: Option<GogPriority>,
) -> anyhow::Result<Option<String>> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let Some(first) = account().await? else {
        return Ok(None);
    };
    {
        let tokens = GAME_TOKENS.lock();
        if let Some(known) = tokens.get(&client.client_id) {
            if known.account == first.user_id && known.expires_at - TOKEN_MARGIN_MS > now_ms() {
                return Ok(Some(known.token.clone()));
            }
        }
    }
    let mut attempt = 0;
    loop {
        PACER.take(priority).await;
        let Some(credential) = account().await? else {
            return Ok(None);
        };
        // PORT-NOTE: accounts/api.ts formBody (URLSearchParams of the defined fields) written out here: the same
        // application/x-www-form-urlencoded text, without depending on that module's signature.
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &client.client_id)
            .append_pair("client_secret", &client.client_secret)
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", &credential.refresh_token)
            // Galaxy's own request for a game's token: no new sign-in session for the account.
            .append_pair("without_new_session", "1")
            .finish();
        let answer = transport::json(
            TOKEN_URL,
            Request::post(
                vec![
                    (
                        "Content-Type",
                        "application/x-www-form-urlencoded".to_string(),
                    ),
                    ("User-Agent", USER_AGENT.to_string()),
                ],
                form,
            ),
            // Paced above already (the account is read after the wait).
            transport::paced_options(20_000, 0, None),
        )
        .await;
        let body = match answer {
            Ok(body) => body,
            Err(err) => {
                let Some(status) = transport::http_status(&err) else {
                    return Err(err);
                };
                if status == 401
                    || (status == 400 && oauth_error(&err).as_deref() == Some("invalid_grant"))
                {
                    // A refresh of the account may have replaced the refresh token meanwhile: once more with the new
                    // one.
                    let now = if attempt == 0 { account().await? } else { None };
                    if let Some(now) = now {
                        if now.refresh_token != credential.refresh_token {
                            attempt += 1;
                            continue;
                        }
                    }
                    return Err(GogAuthError::new().into());
                }
                return Err(err);
            }
        };
        // PORT-NOTE: TS takes any truthy `access_token`; only a non-empty string is one here (it is sent as a header).
        let Some(access_token) = body
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            return Err(anyhow::anyhow!("GOG gave no token for the game"));
        };
        let expires = body.get("expires_in").map(js_number).unwrap_or(f64::NAN);
        let expires_in = if expires > 0.0 {
            (expires * 1000.0) as i64
        } else {
            3_600_000
        };
        GAME_TOKENS.lock().insert(
            client.client_id.clone(),
            GameToken {
                token: access_token.to_string(),
                expires_at: now_ms().saturating_add(expires_in),
                account: credential.user_id.clone(),
            },
        );
        return Ok(Some(access_token.to_string()));
    }
}

/// Forget the game tokens (a sign-out).
pub fn forget_gog_tokens() {
    GAME_TOKENS.lock().clear();
}

/// One achievement as gameplay.gog.com gives it; every field is read leniently (absent: `Value::Null`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GogAchievementItem {
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub achievement_id: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub achievement_key: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub name: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub description: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub image_url_unlocked: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub image_url_locked: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub visible: Value,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub date_unlocked: Value,
}

/// The user's achievements of the game, every page; `None` when GOG has none for the game (404).
pub async fn gog_achievement_items(
    client: &GogClient,
    user_id: &str,
    token: &str,
    locale: Option<&str>,
    priority: Option<GogPriority>,
) -> anyhow::Result<Option<Vec<GogAchievementItem>>> {
    let locale = locale.unwrap_or("en-US");
    let priority = priority.unwrap_or(GogPriority::Scan);
    let mut items: Vec<GogAchievementItem> = Vec::new();
    let mut page_token: Option<String> = None;
    for page in 0..MAX_PAGES {
        let mut url = achievements_url(&client.client_id, user_id);
        if let Some(page_token) = page_token.as_deref().filter(|t| !t.is_empty()) {
            url.push_str("?page_token=");
            url.push_str(&js::encode_uri_component(page_token));
        }
        let body = match transport::json(
            &url,
            Request::get(vec![
                ("Authorization", format!("Bearer {token}")),
                ("X-Gog-Lc", locale.to_string()),
                ("Accept", "application/json".to_string()),
                ("User-Agent", USER_AGENT.to_string()),
            ]),
            request(priority, 1),
        )
        .await
        {
            Ok(body) => body,
            Err(err) => {
                let status = transport::http_status(&err);
                if status == Some(404) {
                    return Ok(if page == 0 { None } else { Some(items) });
                }
                // The game's token was refused (it ended early, or the game is not this account's): a new one is asked
                // next time. Not the account's failure (GOG just gave the token for it): read_gog_achievements asks
                // once more.
                if status == Some(401) || status == Some(403) {
                    GAME_TOKENS.lock().remove(&client.client_id);
                }
                return Err(err);
            }
        };
        if let Some(rows) = field(&body, "items")?.and_then(Value::as_array) {
            // An entry that is not an object has none of the fields.
            items.extend(rows.iter().map(|row| {
                serde_json::from_value::<GogAchievementItem>(row.clone()).unwrap_or_default()
            }));
        }
        match body.get("page_token").and_then(Value::as_str) {
            Some(next) if !next.is_empty() && next != "0" => page_token = Some(next.to_string()),
            _ => break,
        }
    }
    Ok(Some(items))
}

/// GOG's items as PlayOut's list: unlocked first come in GOG's order, as Galaxy shows them.
pub fn map_gog_achievements(items: &[GogAchievementItem]) -> AchievementsInfo {
    let mut list: Vec<AchievementsInfoListItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in items {
        let id = text(&item.achievement_key).or_else(|| {
            // String(item.achievement_id ?? '')
            let id = if item.achievement_id.is_null() {
                String::new()
            } else {
                js_string(&item.achievement_id)
            };
            text(&Value::String(id))
        });
        let Some(id) = id else {
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        seen.insert(id.clone());
        let when = text(&item.date_unlocked);
        let unlocked_at = when
            .as_deref()
            .and_then(js_date_parse)
            .map(|date| to_iso_string(&date));
        let unlocked = when.is_some();
        let icon = if unlocked {
            https_url(&item.image_url_unlocked).or_else(|| https_url(&item.image_url_locked))
        } else {
            https_url(&item.image_url_locked).or_else(|| https_url(&item.image_url_unlocked))
        };
        list.push(AchievementsInfoListItem {
            name: text(&item.name).unwrap_or_else(|| id.clone()),
            id,
            description: text(&item.description),
            unlocked,
            unlocked_at,
            icon,
            hidden: if item.visible == Value::Bool(false) {
                Some(true)
            } else {
                None
            },
            ..Default::default()
        });
    }
    AchievementsInfo {
        provider: Some(AchievementsProvider::Gog),
        total: list.len() as i64,
        unlocked: list.iter().filter(|a| a.unlocked).count() as i64,
        points: None,
        url: None,
        list,
    }
}

/// What GOG says about one game's achievements for the signed-in account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum GogRead {
    #[serde(rename = "list")]
    List { info: AchievementsInfo },
    /// GOG has no achievements for it: its list is empty and its product page lists none.
    #[serde(rename = "none")]
    None,
    /// GOG gave no list, but its product page lists achievements (none synced yet, a game Galaxy never ran).
    #[serde(rename = "unknown")]
    Unknown,
    /// Not signed in to GOG in PlayOut.
    #[serde(rename = "signed-out")]
    SignedOut,
}

impl GogRead {
    /// The `kind` discriminant, as the original spells it.
    pub fn kind(&self) -> &'static str {
        match self {
            GogRead::List { .. } => "list",
            GogRead::None => "none",
            GogRead::Unknown => "unknown",
            GogRead::SignedOut => "signed-out",
        }
    }
}

/// `typeof gogClientOf`, as a replaceable dependency.
pub type GogClientOfFn =
    Arc<dyn Fn(String, GogPriority) -> BoxFut<anyhow::Result<Option<GogClient>>> + Send + Sync>;
/// `typeof gogListsAchievements`, as a replaceable dependency.
pub type GogListsAchievementsFn =
    Arc<dyn Fn(String, GogPriority) -> BoxFut<anyhow::Result<Option<bool>>> + Send + Sync>;
/// `typeof gogGameToken`, as a replaceable dependency.
pub type GogTokenFn = Arc<
    dyn Fn(GogClient, GogAccountFn, GogPriority) -> BoxFut<anyhow::Result<Option<String>>>
        + Send
        + Sync,
>;
/// `typeof gogAchievementItems` (client, user id, token, locale, priority), as a replaceable dependency.
pub type GogItemsFn = Arc<
    dyn Fn(
            GogClient,
            String,
            String,
            String,
            GogPriority,
        ) -> BoxFut<anyhow::Result<Option<Vec<GogAchievementItem>>>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct GogReadDeps {
    pub account: GogAccountFn,
    pub client_of: Option<GogClientOfFn>,
    pub lists_achievements: Option<GogListsAchievementsFn>,
    pub token: Option<GogTokenFn>,
    pub items: Option<GogItemsFn>,
    pub locale: Option<Arc<dyn Fn() -> String + Send + Sync>>,
}

impl GogReadDeps {
    /// The dependencies with GOG's own requests: only the account is asked of the caller.
    pub fn new(account: GogAccountFn) -> Self {
        GogReadDeps {
            account,
            client_of: None,
            lists_achievements: None,
            token: None,
            items: None,
            locale: None,
        }
    }
}

/// Clients by product (public and fixed per build): read once per run.
static CLIENTS: LazyLock<Mutex<HashMap<String, Option<GogClient>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// No list from GOG: "none" only when the product page lists no achievements either.
async fn no_list(
    product_id: &str,
    deps: &GogReadDeps,
    priority: GogPriority,
) -> anyhow::Result<GogRead> {
    let lists = match &deps.lists_achievements {
        Some(lists) => lists(product_id.to_string(), priority).await?,
        None => gog_lists_achievements(product_id, Some(priority)).await?,
    };
    Ok(if lists == Some(false) {
        GogRead::None
    } else {
        GogRead::Unknown
    })
}

/// One game's achievements with the signed-in GOG account. Throws when GOG could not be asked: a GogAuthError when it
/// refused the account itself, else this game's failure. A page open's requests (`priority`) go before the scan's.
pub async fn read_gog_achievements(
    product_id: &str,
    deps: &GogReadDeps,
    priority: Option<GogPriority>,
) -> anyhow::Result<GogRead> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let Some(account) = (deps.account)().await? else {
        return Ok(GogRead::SignedOut);
    };
    let known = CLIENTS.lock().get(product_id).cloned();
    let client = match known {
        Some(client) => client,
        None => {
            let client = match &deps.client_of {
                Some(client_of) => client_of(product_id.to_string(), priority).await?,
                None => gog_client_of(product_id, Some(priority)).await?,
            };
            CLIENTS
                .lock()
                .insert(product_id.to_string(), client.clone());
            client
        }
    };
    let Some(client) = client else {
        return no_list(product_id, deps, priority).await;
    };
    let locale = deps
        .locale
        .as_ref()
        .map(|locale| locale())
        .unwrap_or_else(|| "en-US".to_string());
    let mut attempt = 0;
    let items = loop {
        let token = match &deps.token {
            Some(token_of) => token_of(client.clone(), Arc::clone(&deps.account), priority).await?,
            None => gog_game_token(&client, &deps.account, Some(priority)).await?,
        };
        let Some(token) = token else {
            return Ok(GogRead::SignedOut);
        };
        let read = match &deps.items {
            Some(items_of) => {
                items_of(
                    client.clone(),
                    account.user_id.clone(),
                    token,
                    locale.clone(),
                    priority,
                )
                .await
            }
            None => {
                gog_achievement_items(
                    &client,
                    &account.user_id,
                    &token,
                    Some(&locale),
                    Some(priority),
                )
                .await
            }
        };
        match read {
            Ok(items) => break items,
            Err(err) => {
                // The game's token was refused: once more with a new one (gog_achievement_items dropped the refused
                // one).
                if attempt == 0 && transport::http_status(&err) == Some(401) {
                    attempt += 1;
                    continue;
                }
                return Err(err);
            }
        }
    };
    match items {
        Some(items) if !items.is_empty() => Ok(GogRead::List {
            info: map_gog_achievements(&items),
        }),
        _ => no_list(product_id, deps, priority).await,
    }
}

/// Tests: forget the clients and tokens read.
pub fn reset_gog_caches() {
    CLIENTS.lock().clear();
    GAME_TOKENS.lock().clear();
}

/// JavaScript value semantics the achievement readers (gog.rs, epic.rs, retroachievements.rs) depend on.
pub(crate) mod js {
    use chrono::{DateTime, Datelike, Utc};
    use serde_json::Value;

    pub(crate) use playout_shared::js_date::js_date_parse;

    /// The characters `String.prototype.trim` removes (WhiteSpace and LineTerminator).
    pub(crate) fn is_js_space(c: char) -> bool {
        matches!(
            c,
            '\u{9}'..='\u{D}'
                | ' '
                | '\u{A0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
        )
    }

    /// `String.prototype.trim`.
    pub(crate) fn js_trim(s: &str) -> &str {
        s.trim_matches(is_js_space)
    }

    /// A non-blank string, trimmed; `None` for anything else.
    pub(crate) fn text(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => {
                let trimmed = js_trim(s);
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            _ => None,
        }
    }

    /// `/^https:\/\//i`.
    pub(crate) fn is_https(s: &str) -> bool {
        s.len() >= 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"https://")
    }

    /// A non-blank https address, trimmed; `None` for anything else.
    pub(crate) fn https_url(v: &Value) -> Option<String> {
        text(v).filter(|s| is_https(s))
    }

    /// `String(number)` for the numbers JSON carries.
    pub(crate) fn js_number_to_string(n: f64) -> String {
        if n.is_nan() {
            "NaN".to_string()
        } else if n.is_infinite() {
            let text = if n > 0.0 { "Infinity" } else { "-Infinity" };
            text.to_string()
        } else if n == 0.0 {
            // -0 as well.
            "0".to_string()
        } else if (1e-6..1e21).contains(&n.abs()) {
            format!("{n}")
        } else {
            // "1e-7", and "1e+21" where Rust writes "1e21".
            let text = format!("{n:e}");
            match text.split_once('e') {
                Some((digits, exponent)) if !exponent.starts_with('-') => {
                    format!("{digits}e+{exponent}")
                }
                _ => text,
            }
        }
    }

    /// `String(value)` of a JSON value.
    // PORT-NOTE: a whole number keeps every digit; JavaScript rounds one above 2^53 (a store's id would come out wrong).
    pub(crate) fn js_string(v: &Value) -> String {
        match v {
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => match (n.as_i64(), n.as_u64()) {
                (Some(i), _) => i.to_string(),
                (_, Some(u)) => u.to_string(),
                _ => js_number_to_string(n.as_f64().unwrap_or(f64::NAN)),
            },
            Value::String(s) => s.clone(),
            // Array.prototype.join: null entries are empty.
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

    /// `Number(value)` of a JSON value (`null` is 0, as in JavaScript; an absent field is the caller's NaN).
    pub(crate) fn js_number(v: &Value) -> f64 {
        match v {
            Value::Null => 0.0,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
            Value::String(s) => js_number_of_str(s),
            Value::Array(items) => match items.len() {
                0 => 0.0,
                1 => js_number_of_str(&js_string(v)),
                _ => f64::NAN,
            },
            Value::Object(_) => f64::NAN,
        }
    }

    /// `Number(field)` of an object's field: NaN when the field is absent (`undefined`).
    pub(crate) fn js_number_field(v: Option<&Value>) -> f64 {
        v.map(js_number).unwrap_or(f64::NAN)
    }

    fn js_number_of_str(s: &str) -> f64 {
        let t = js_trim(s);
        if t.is_empty() {
            return 0.0;
        }
        let lower = t.to_ascii_lowercase();
        let radix = |digits: &str, radix: u32| -> f64 {
            if digits.is_empty() {
                return f64::NAN;
            }
            digits
                .chars()
                .try_fold(0.0_f64, |n, c| {
                    Some(n * f64::from(radix) + f64::from(c.to_digit(radix)?))
                })
                .unwrap_or(f64::NAN)
        };
        if let Some(hex) = lower.strip_prefix("0x") {
            return radix(hex, 16);
        }
        if let Some(oct) = lower.strip_prefix("0o") {
            return radix(oct, 8);
        }
        if let Some(bin) = lower.strip_prefix("0b") {
            return radix(bin, 2);
        }
        match t {
            "Infinity" | "+Infinity" => return f64::INFINITY,
            "-Infinity" => return f64::NEG_INFINITY,
            _ => {}
        }
        // Rust's parser also takes "inf", "nan" and "infinity", which JavaScript does not.
        if !t
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
        {
            return f64::NAN;
        }
        t.parse::<f64>().unwrap_or(f64::NAN)
    }

    /// `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded as UTF-8.
    pub(crate) fn encode_uri_component(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
                )
            {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// `text.slice(0, units)` counted in UTF-16 code units (a pair that would be cut in half is left out).
    pub(crate) fn js_slice_start(s: &str, units: usize) -> &str {
        let mut used = 0;
        for (at, c) in s.char_indices() {
            used += c.len_utf16();
            if used > units {
                return &s[..at];
            }
        }
        s
    }

    /// `Date.prototype.toISOString` (a year outside 0 to 9999 has a sign and six digits).
    pub(crate) fn to_iso_string(date: &DateTime<Utc>) -> String {
        let year = date.year();
        let year = if (0..=9999).contains(&year) {
            format!("{year:04}")
        } else {
            format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
        };
        format!("{year}{}", date.format("-%m-%dT%H:%M:%S%.3fZ"))
    }
}

/// The one place the achievement readers (gog.rs, epic.rs, retroachievements.rs) touch `scrapers/http`: requests go
/// out through `json` / `bytes`, and an error's HTTP details are read through `http_status` / `http_body`. In tests
/// the requests go to a scripted `fetch` instead (`testing`), as the original tests stub the global `fetch`.
pub(crate) mod transport {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use serde_json::Value;

    #[cfg_attr(test, allow(unused_imports))]
    use crate::scrapers::http::{
        http_bytes, http_json, HttpError, HttpErrorInfo, HttpOptions, Limiter, RateLimiter,
        RequestInit,
    };

    pub(crate) type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
    /// A limiter's `take`: resolves when the next request may go.
    pub(crate) type TakeFn = Arc<dyn Fn() -> BoxFut<()> + Send + Sync>;

    /// What a request sends (the `RequestInit` of the original calls).
    #[derive(Debug, Clone)]
    pub(crate) struct Request {
        pub method: &'static str,
        pub headers: Vec<(&'static str, String)>,
        pub body: Option<String>,
    }

    impl Request {
        pub(crate) fn get(headers: Vec<(&'static str, String)>) -> Self {
            Request {
                method: "GET",
                headers,
                body: None,
            }
        }

        pub(crate) fn post(headers: Vec<(&'static str, String)>, body: String) -> Self {
            Request {
                method: "POST",
                headers,
                body: Some(body),
            }
        }
    }

    struct FnLimiter(TakeFn);

    #[async_trait::async_trait]
    impl Limiter for FnLimiter {
        async fn take(&self) {
            (self.0)().await
        }
    }

    /// `{ timeoutMs, retries, limiter: { take } }`.
    pub(crate) fn paced_options(
        timeout_ms: u64,
        retries: u32,
        limiter: Option<TakeFn>,
    ) -> HttpOptions {
        HttpOptions {
            timeout_ms: Some(timeout_ms),
            retries: Some(retries),
            limiter: limiter.map(|take| Arc::new(FnLimiter(take)) as Arc<dyn Limiter>),
            ..Default::default()
        }
    }

    /// `new RateLimiter(perSecond, burst)`, as its `take`. In tests it never waits: rate limiting is covered by the
    /// http tests, here it would only slow the suite down (the original tests mock the class the same way).
    #[cfg(test)]
    pub(crate) fn rate_limiter(_per_second: f64, _burst: f64) -> TakeFn {
        Arc::new(|| -> BoxFut<()> { Box::pin(async {}) })
    }

    /// `new RateLimiter(perSecond, burst)`, as its `take`.
    #[cfg(not(test))]
    pub(crate) fn rate_limiter(per_second: f64, burst: f64) -> TakeFn {
        let limiter = Arc::new(RateLimiter::new(per_second, Some(burst)));
        Arc::new(move || -> BoxFut<()> {
            let limiter = Arc::clone(&limiter);
            Box::pin(async move { limiter.take().await })
        })
    }

    #[cfg(not(test))]
    fn init(request: Request) -> RequestInit {
        RequestInit {
            method: Some(request.method.to_string()),
            headers: request
                .headers
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
            body: request.body.map(Into::into),
            ..Default::default()
        }
    }

    /// httpJson: the parsed JSON body; an HttpError for a non-2xx answer, a network failure or a body that is no JSON.
    #[cfg(not(test))]
    pub(crate) async fn json(
        url: &str,
        request: Request,
        options: HttpOptions,
    ) -> anyhow::Result<Value> {
        http_json::<Value>(url, init(request), options)
            .await
            .map_err(anyhow::Error::from)
    }

    /// httpJson, answered by the scripted fetch.
    #[cfg(test)]
    pub(crate) async fn json(
        url: &str,
        request: Request,
        _options: HttpOptions,
    ) -> anyhow::Result<Value> {
        testing::json(url, request)
    }

    /// httpBytes: the raw body.
    #[cfg(not(test))]
    pub(crate) async fn bytes(
        url: &str,
        request: Request,
        options: HttpOptions,
    ) -> anyhow::Result<Vec<u8>> {
        let answer = http_bytes(url, init(request), options)
            .await
            .map_err(anyhow::Error::from)?;
        Ok(answer.data.into())
    }

    /// httpBytes, answered by the scripted fetch.
    #[cfg(test)]
    pub(crate) async fn bytes(
        url: &str,
        request: Request,
        _options: HttpOptions,
    ) -> anyhow::Result<Vec<u8>> {
        testing::bytes(url, request)
    }

    /// `new HttpError(message, { status, url, body })`.
    pub(crate) fn http_error(
        message: String,
        status: u16,
        url: &str,
        body: Option<String>,
    ) -> HttpError {
        HttpError::new(
            message,
            HttpErrorInfo {
                status: status.into(),
                url: url.to_string(),
                body,
                ..Default::default()
            },
        )
    }

    /// The status of an HttpError (0: a network failure); `None` when the error is not one.
    pub(crate) fn http_status(err: &anyhow::Error) -> Option<i64> {
        err.downcast_ref::<HttpError>().map(|e| e.status as i64)
    }

    /// The body excerpt of an HttpError, when it has one.
    pub(crate) fn http_body(err: &anyhow::Error) -> Option<String> {
        err.downcast_ref::<HttpError>().and_then(|e| e.body.clone())
    }

    /// The message of an HttpError; `None` when the error is not one.
    pub(crate) fn http_message(err: &anyhow::Error) -> Option<String> {
        err.downcast_ref::<HttpError>().map(|e| e.to_string())
    }

    /// The scripted `fetch` of the tests (`vi.stubGlobal('fetch', fetchMock)` in the original ones).
    #[cfg(test)]
    pub(crate) mod testing {
        use std::collections::VecDeque;
        use std::sync::Arc;

        use parking_lot::{Mutex, MutexGuard};
        use serde_json::Value;

        use super::{http_error, Request};

        /// One request as `fetch` got it.
        #[derive(Debug, Clone)]
        pub(crate) struct FetchCall {
            pub url: String,
            pub method: String,
            pub headers: Vec<(String, String)>,
            pub body: Option<String>,
        }

        impl FetchCall {
            /// A header by name, case-insensitive (as `Headers.get`).
            pub(crate) fn header(&self, name: &str) -> Option<&str> {
                self.headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.as_str())
            }

            /// The address, parsed.
            pub(crate) fn parsed_url(&self) -> url::Url {
                url::Url::parse(&self.url).expect("a request URL")
            }

            /// A query parameter of the address (`url.searchParams.get`).
            pub(crate) fn query(&self, name: &str) -> Option<String> {
                self.parsed_url()
                    .query_pairs()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
            }

            /// A field of an application/x-www-form-urlencoded body (`new URLSearchParams(body).get`).
            pub(crate) fn form(&self, name: &str) -> Option<String> {
                url::form_urlencoded::parse(self.body.as_deref().unwrap_or("").as_bytes())
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
            }

            /// The body, parsed as JSON.
            pub(crate) fn json_body(&self) -> Value {
                serde_json::from_str(self.body.as_deref().unwrap_or("")).expect("a JSON body")
            }
        }

        /// What `fetch` answers: a response, or a rejection (a network failure).
        pub(crate) enum FetchReply {
            Response { status: u16, body: Vec<u8> },
            Failure(String),
        }

        /// `new Response(JSON.stringify(body), { status })`.
        pub(crate) fn json_reply(body: Value, status: u16) -> FetchReply {
            FetchReply::Response {
                status,
                body: serde_json::to_vec(&body).expect("serializable"),
            }
        }

        type Once = Box<dyn FnOnce() -> FetchReply + Send>;
        type Always = Arc<dyn Fn() -> FetchReply + Send + Sync>;

        struct State {
            queue: VecDeque<Once>,
            always: Option<Always>,
            calls: Vec<FetchCall>,
        }

        static STATE: Mutex<State> = Mutex::new(State {
            queue: VecDeque::new(),
            always: None,
            calls: Vec::new(),
        });
        /// These tests share module-level state (the caches, the scripted fetch): one at a time.
        static LOCK: Mutex<()> = Mutex::new(());

        /// The installed mock; the test that holds it is the only one running against the shared state.
        pub(crate) struct FetchMock {
            _guard: MutexGuard<'static, ()>,
        }

        impl FetchMock {
            /// `fetchMock.mockReset()` + `vi.stubGlobal('fetch', fetchMock)`, held until dropped.
            pub(crate) fn install() -> Self {
                let guard = LOCK.lock();
                let mock = FetchMock { _guard: guard };
                mock.reset();
                mock
            }

            /// `mockReset`: no answers queued, no calls recorded.
            pub(crate) fn reset(&self) {
                let mut state = STATE.lock();
                state.queue.clear();
                state.always = None;
                state.calls.clear();
            }

            /// `mockResolvedValueOnce(json(body, status))`.
            pub(crate) fn once_json(&self, body: Value, status: u16) -> &Self {
                self.once(json_reply(body, status))
            }

            /// `mockResolvedValueOnce(response)`.
            pub(crate) fn once(&self, reply: FetchReply) -> &Self {
                STATE.lock().queue.push_back(Box::new(move || reply));
                self
            }

            /// `mockImplementationOnce(fn)`.
            pub(crate) fn once_with(
                &self,
                reply: impl FnOnce() -> FetchReply + Send + 'static,
            ) -> &Self {
                STATE.lock().queue.push_back(Box::new(reply));
                self
            }

            /// `mockRejectedValue(new TypeError(message))`: every later call fails.
            pub(crate) fn always_failing(&self, message: &str) -> &Self {
                let message = message.to_string();
                STATE.lock().always = Some(Arc::new(move || FetchReply::Failure(message.clone())));
                self
            }

            /// `fetchMock.mock.calls`.
            pub(crate) fn calls(&self) -> Vec<FetchCall> {
                STATE.lock().calls.clone()
            }

            /// One call (panics when there was none at that index).
            pub(crate) fn call(&self, index: usize) -> FetchCall {
                self.calls()
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| panic!("no fetch call {index}"))
            }

            /// `toHaveBeenCalledTimes`.
            pub(crate) fn call_count(&self) -> usize {
                STATE.lock().calls.len()
            }
        }

        fn fetch(url: &str, request: Request) -> FetchReply {
            let (once, always) = {
                let mut state = STATE.lock();
                state.calls.push(FetchCall {
                    url: url.to_string(),
                    method: request.method.to_string(),
                    headers: request
                        .headers
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.clone()))
                        .collect(),
                    body: request.body.clone(),
                });
                (state.queue.pop_front(), state.always.clone())
            };
            match (once, always) {
                (Some(once), _) => once(),
                (None, Some(always)) => always(),
                (None, None) => FetchReply::Failure("no fetch answer was queued".to_string()),
            }
        }

        /// What `request` in scrapers/http makes of an answer (no retries here: the http tests cover them).
        fn body_of(url: &str, request: Request) -> anyhow::Result<(u16, Vec<u8>)> {
            match fetch(url, request) {
                FetchReply::Failure(message) => {
                    Err(
                        http_error(format!("network error: {message} ({url})"), 0, url, None)
                            .into(),
                    )
                }
                FetchReply::Response { status, body } => {
                    if (200..300).contains(&status) {
                        Ok((status, body))
                    } else {
                        let text = String::from_utf8_lossy(&body);
                        Err(http_error(
                            format!("HTTP {status} for {url}"),
                            status,
                            url,
                            Some(text.chars().take(500).collect()),
                        )
                        .into())
                    }
                }
            }
        }

        pub(crate) fn json(url: &str, request: Request) -> anyhow::Result<Value> {
            let (status, body) = body_of(url, request)?;
            let text = String::from_utf8_lossy(&body);
            let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
            serde_json::from_str::<Value>(text).map_err(|_| {
                http_error(
                    format!("invalid JSON from {url}"),
                    status,
                    url,
                    Some(text.chars().take(500).collect()),
                )
                .into()
            })
        }

        pub(crate) fn bytes(url: &str, request: Request) -> anyhow::Result<Vec<u8>> {
            Ok(body_of(url, request)?.1)
        }
    }
}
