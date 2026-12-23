// Epic Games achievements, read the way Legendary and Heroic read them (legendary/api/egs.py get_game_achievements and
// get_game_achievements_user, queries in legendary/models/gql.py): the launcher store's GraphQL service. A game's
// achievement definitions are public (no login) and keyed by its sandbox id, which is the namespace PlayOut already
// stores in `extra.epicNamespace`; the signed-in account's unlocks come from the same service with the launcher's
// access token, joined to the definitions by achievement name. The definitions alone say whether a game has
// achievements at all (totalAchievements null or 0): that is the only answer PlayOut takes as "none".
//
// launcher.store.epicgames.com, not store.epicgames.com: the latter is behind a Cloudflare check that answers Node's
// fetch with a challenge page. This is Epic's own launcher service, not a published API: when Epic changes it, reads
// fail quietly (logged, retried later) and nothing else breaks. Tokens are never logged or stored here.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::scrapers::http::{HttpError, HttpOptions};

use super::gog::js::{https_url, js_date_parse, js_slice_start, text, to_iso_string};
use super::gog::transport::{self, BoxFut, Request};
use super::gog::{GogPriority, PriorityPacer};

const GRAPHQL_URL: &str = "https://launcher.store.epicgames.com/graphql";
/// Epic's check of an access token: 200 with the token's account when Epic accepts it, 401 when not. Legendary asks the
/// same (EPCAPI.resume_session in legendary/api/egs.py: GET https://{_oauth_host}/account/api/oauth/verify).
const VERIFY_URL: &str =
    "https://account-public-service-prod03.ol.epicgames.com/account/api/oauth/verify";

/// The user agent Legendary sends to the launcher store's GraphQL service (EPCAPI._store_user_agent in
/// legendary/api/egs.py, https://github.com/derrod/legendary; Heroic runs Legendary for its Epic games).
pub const EPIC_STORE_USER_AGENT: &str = "EpicGamesLauncher/14.0.8-22004686+++Portal+Release-Live";

const DEFINITIONS_QUERY: &str = "query Achievement($sandboxId: String!, $locale: String!) {
  Achievement {
    productAchievementsRecordBySandbox(sandboxId: $sandboxId, locale: $locale) {
      totalAchievements
      totalProductXP
      achievements {
        achievement {
          name
          hidden
          unlockedDisplayName
          lockedDisplayName
          unlockedDescription
          lockedDescription
          unlockedIconLink
          lockedIconLink
          XP
        }
      }
    }
  }
}";

const PLAYER_QUERY: &str = "query PlayerAchievement($epicAccountId: String!, $sandboxId: String!) {
  PlayerAchievement {
    playerAchievementGameRecordsBySandbox(epicAccountId: $epicAccountId, sandboxId: $sandboxId) {
      records {
        totalXP
        totalUnlocked
        playerAchievements {
          playerAchievement {
            achievementName
            unlocked
            unlockDate
            XP
          }
        }
      }
    }
  }
}";

/// Whose request it is: a game page being opened goes before the background scan's.
// PORT-NOTE: the same two values as GogPriority ('page' | 'scan'), and handed to the same PriorityPacer: one type.
pub type EpicPriority = GogPriority;

/// About one request a second, shared by every Epic achievements request; a page open's go first.
static PACER: LazyLock<PriorityPacer> =
    LazyLock::new(|| PriorityPacer::new(transport::rate_limiter(1.0, 2.0)));

fn request(priority: EpicPriority) -> HttpOptions {
    transport::paced_options(
        20_000,
        1,
        Some(Arc::new(move || -> BoxFut<()> {
            Box::pin(PACER.take(priority))
        })),
    )
}
/// A game's definitions are read again after this long (they change only when the game adds achievements).
const DEFINITIONS_TTL_MS: i64 = 6 * 60 * 60 * 1000;
/// A token refused with a server error (Epic answers a bad token with a 500) is refreshed at most this often.
const SERVER_ERROR_REFRESH_MS: i64 = 10 * 60 * 1000;
/// Server errors (or answers that are no JSON) for this many games in a row: Epic's service is down for everyone.
const SERVER_ERRORS_FOR_ALL: u32 = 3;

/// The signed-in Epic account, as the achievements need it (never logged).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpicAccountCredential {
    pub account_id: String,
    pub access_token: String,
}

impl std::fmt::Debug for EpicAccountCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never logged: the access token is masked.
        f.debug_struct("EpicAccountCredential")
            .field("account_id", &self.account_id)
            .field("access_token", &"***")
            .finish()
    }
}

/// Epic's GraphQL answered with errors and no data the query asked for (the service changed, or refused the token).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EpicGraphqlError {
    pub message: String,
    /// The errors mention authentication: the token was refused.
    pub auth: bool,
}

impl EpicGraphqlError {
    pub fn new(message: impl Into<String>, auth: bool) -> Self {
        EpicGraphqlError {
            message: message.into(),
            auth,
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// One GraphQL request; the answer is `{ data?, errors? }` as Epic sent it.
async fn graphql(
    query: &str,
    variables: &[(&str, &str)],
    priority: EpicPriority,
    token: Option<&str>,
) -> anyhow::Result<Value> {
    let mut headers = vec![
        ("Content-Type", "application/json".to_string()),
        ("Accept", "application/json".to_string()),
        ("User-Agent", EPIC_STORE_USER_AGENT.to_string()),
    ];
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        headers.push(("Authorization", format!("bearer {token}")));
    }
    let mut vars = Map::new();
    for (name, value) in variables {
        vars.insert((*name).to_string(), Value::String((*value).to_string()));
    }
    let mut body = Map::new();
    body.insert("query".to_string(), Value::String(query.to_string()));
    body.insert("variables".to_string(), Value::Object(vars));
    transport::json(
        GRAPHQL_URL,
        Request::post(headers, Value::Object(body).to_string()),
        request(priority),
    )
    .await
}

/// Whether a GraphQL answer carries errors: then its data (even when present) may be partial and is not trusted.
fn has_errors(answer: &Value) -> bool {
    answer
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
}

/// Epic's error codes of a refused token (errors.com.epicgames.common.authentication.token_verification_failed, ...).
static AUTH_ERROR_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i-u)^errors\.com\.epicgames\.common\.(?:(?:authentication|authorization|oauth)\.|missing_permission$)",
    )
    .expect("a valid pattern")
});
/// Message wording of a refused token (only the message is looked at, never ids or other fields).
static AUTH_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i-u)\b(?:unauthori[sz]ed|unauthenticated|not authenticated|authentication (?:failed|required)|invalid (?:bearer |access )?token|token (?:is )?(?:invalid|expired))\b",
    )
    .expect("a valid pattern")
});

/// A JSON object (not an array, not null).
fn record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// `v === n` for a JSON value.
fn is_number(v: Option<&Value>, n: f64) -> bool {
    matches!(v, Some(Value::Number(x)) if x.as_f64() == Some(n))
}

/// One GraphQL error says the token was refused: a 401/403 status, an auth error code, or an auth message.
pub fn is_epic_auth_error(error: &Value) -> bool {
    let Some(e) = record(Some(error)) else {
        return false;
    };
    let extensions = record(e.get("extensions"));
    let parsed_service: Option<Value>;
    let mut service = record(e.get("serviceResponse"));
    if service.is_none() {
        if let Some(Value::String(raw)) = e.get("serviceResponse") {
            parsed_service = serde_json::from_str::<Value>(raw).ok();
            service = record(parsed_service.as_ref());
        }
    }
    let statuses = [
        e.get("status"),
        e.get("statusCode"),
        extensions.and_then(|x| x.get("status")),
        extensions.and_then(|x| x.get("statusCode")),
    ];
    if statuses
        .iter()
        .any(|s| is_number(*s, 401.0) || is_number(*s, 403.0))
    {
        return true;
    }
    let codes = [
        e.get("errorCode"),
        extensions.and_then(|x| x.get("errorCode")),
        service.and_then(|x| x.get("errorCode")),
    ];
    if codes
        .iter()
        .any(|c| matches!(c, Some(Value::String(code)) if AUTH_ERROR_CODE.is_match(code)))
    {
        return true;
    }
    let code = extensions
        .and_then(|x| x.get("code"))
        .and_then(Value::as_str);
    if code == Some("UNAUTHENTICATED") || code == Some("FORBIDDEN") {
        return true;
    }
    matches!(e.get("message"), Some(Value::String(message)) if AUTH_MESSAGE.is_match(message))
}

/// A GraphQL answer with errors or without the asked data: an EpicGraphqlError naming what Epic said (no token in it).
fn graphql_failure(answer: &Value, what: &str) -> EpicGraphqlError {
    let empty = Vec::new();
    let errors = answer
        .get("errors")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let auth = errors.iter().any(is_epic_auth_error);
    let message = record(errors.first())
        .and_then(|first| first.get("message"))
        .and_then(Value::as_str)
        .map(|message| js_slice_start(message, 200))
        .unwrap_or("no data");
    EpicGraphqlError::new(format!("Epic gave no {what}: {message}"), auth)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpicAchievementDef {
    pub name: String,
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlocked_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlocked_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlocked_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xp: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpicDefinitions {
    /// totalAchievements as Epic states it.
    pub total: i64,
    /// totalProductXP, when Epic gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xp: Option<i64>,
    pub achievements: Vec<EpicAchievementDef>,
}

/// A count: a finite number that is not negative.
// PORT-NOTE: counts and XP are whole numbers (AchievementsInfo carries them as integers); a fraction Epic never sends
// would be cut off here.
fn count(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => {
            let n = n.as_f64()?;
            if n.is_finite() && n >= 0.0 {
                Some(n as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn text_of(v: Option<&Value>) -> Option<String> {
    v.and_then(text)
}

fn https_url_of(v: Option<&Value>) -> Option<String> {
    v.and_then(https_url)
}

/// `typeof v === 'object'` and not null.
fn is_object_like(v: &Value) -> bool {
    v.is_object() || v.is_array()
}

/// The definitions in an answer of the definitions query; `None` when Epic states the game has no achievements
/// (totalAchievements null or 0) in an answer without errors. Throws when the answer carries errors (a null count next
/// to an error is a failure, never "none") or is not the shape Legendary reads (the service changed).
pub fn parse_epic_definitions(answer: &Value) -> Result<Option<EpicDefinitions>, EpicGraphqlError> {
    let defs = answer
        .get("data")
        .and_then(|d| d.get("Achievement"))
        .and_then(|a| a.get("productAchievementsRecordBySandbox"))
        .filter(|defs| is_object_like(defs));
    let defs = match defs {
        Some(defs) if !has_errors(answer) => defs,
        _ => return Err(graphql_failure(answer, "achievement definitions")),
    };
    let total = defs.get("totalAchievements");
    if matches!(total, Some(Value::Null)) || is_number(total, 0.0) {
        return Ok(None);
    }
    let Some(total) = count(total) else {
        return Err(EpicGraphqlError::new(
            "Epic gave an unreadable achievement count",
            false,
        ));
    };
    let mut achievements: Vec<EpicAchievementDef> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let empty = Vec::new();
    let rows = defs
        .get("achievements")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    for row in rows {
        let Some(a) = row.get("achievement") else {
            continue;
        };
        let Some(name) = text_of(a.get("name")) else {
            continue;
        };
        if seen.contains(&name) {
            continue;
        }
        seen.insert(name.clone());
        achievements.push(EpicAchievementDef {
            name,
            hidden: a.get("hidden") == Some(&Value::Bool(true)),
            unlocked_name: text_of(a.get("unlockedDisplayName")),
            locked_name: text_of(a.get("lockedDisplayName")),
            unlocked_description: text_of(a.get("unlockedDescription")),
            locked_description: text_of(a.get("lockedDescription")),
            unlocked_icon: https_url_of(a.get("unlockedIconLink")),
            locked_icon: https_url_of(a.get("lockedIconLink")),
            xp: count(a.get("XP")),
        });
    }
    Ok(Some(EpicDefinitions {
        total,
        xp: count(defs.get("totalProductXP")),
        achievements,
    }))
}

struct CachedDefinitions {
    at: i64,
    value: Option<EpicDefinitions>,
}

/// Definitions by sandbox and locale, in memory only.
static DEFINITIONS_CACHE: LazyLock<Mutex<HashMap<String, CachedDefinitions>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A game's achievement definitions (public, no login); `None` when it has none.
pub async fn epic_achievement_definitions(
    sandbox_id: &str,
    locale: Option<&str>,
    priority: Option<EpicPriority>,
) -> anyhow::Result<Option<EpicDefinitions>> {
    let locale = locale.unwrap_or("en-US");
    let priority = priority.unwrap_or(GogPriority::Scan);
    let key = format!("{sandbox_id}\n{locale}");
    {
        let cache = DEFINITIONS_CACHE.lock();
        if let Some(known) = cache.get(&key) {
            if now_ms() - known.at < DEFINITIONS_TTL_MS {
                return Ok(known.value.clone());
            }
        }
    }
    let answer = graphql(
        DEFINITIONS_QUERY,
        &[("sandboxId", sandbox_id), ("locale", locale)],
        priority,
        None,
    )
    .await?;
    let value = parse_epic_definitions(&answer)?;
    DEFINITIONS_CACHE.lock().insert(
        key,
        CachedDefinitions {
            at: now_ms(),
            value: value.clone(),
        },
    );
    Ok(value)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpicPlayerAchievement {
    pub name: String,
    pub unlocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlock_date: Option<String>,
}

/// The account's achievements of the game in an answer of the player query; `None` when Epic gave no records. Epic
/// gives none both for a game the account never unlocked anything in and for a request whose token it ignored, so
/// `None` is "nothing unlocked" only once the token is known to be accepted (read_epic_achievements checks it). Throws
/// when the answer carries errors (an auth one: the token was refused) or is not the shape Legendary reads.
pub fn parse_epic_player(
    answer: &Value,
) -> Result<Option<Vec<EpicPlayerAchievement>>, EpicGraphqlError> {
    let holder = answer
        .get("data")
        .and_then(|d| d.get("PlayerAchievement"))
        .and_then(|p| p.get("playerAchievementGameRecordsBySandbox"))
        .filter(|holder| is_object_like(holder));
    let holder = match holder {
        Some(holder) if !has_errors(answer) => holder,
        _ => return Err(graphql_failure(answer, "player achievements")),
    };
    let records = match holder.get("records").and_then(Value::as_array) {
        Some(records) if !records.is_empty() => records,
        _ => return Ok(None),
    };
    let mut out: Vec<EpicPlayerAchievement> = Vec::new();
    let empty = Vec::new();
    for rec in records {
        let rows = rec
            .get("playerAchievements")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for row in rows {
            let Some(p) = row.get("playerAchievement") else {
                continue;
            };
            let Some(name) = text_of(p.get("achievementName")) else {
                continue;
            };
            out.push(EpicPlayerAchievement {
                name,
                unlocked: p.get("unlocked") == Some(&Value::Bool(true)),
                unlock_date: text_of(p.get("unlockDate")),
            });
        }
    }
    Ok(Some(out))
}

/// The account's achievements of the game (`None`: Epic gave no records, see parse_epic_player); HttpError /
/// EpicGraphqlError when Epic refused or failed.
pub async fn epic_player_achievements(
    credential: &EpicAccountCredential,
    sandbox_id: &str,
    priority: Option<EpicPriority>,
) -> anyhow::Result<Option<Vec<EpicPlayerAchievement>>> {
    let answer = graphql(
        PLAYER_QUERY,
        &[
            ("epicAccountId", credential.account_id.as_str()),
            ("sandboxId", sandbox_id),
        ],
        priority.unwrap_or(GogPriority::Scan),
        Some(&credential.access_token),
    )
    .await?;
    Ok(parse_epic_player(&answer)?)
}

fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}
/// The account and access token (a hash only) Epic last said it accepts.
static ACCEPTED_TOKEN: Mutex<Option<String>> = Mutex::new(None);

/// Whether Epic accepts the access token for the account (asked once per token). False when Epic refuses it; throws
/// when Epic could not be asked.
pub async fn epic_token_accepted(
    credential: &EpicAccountCredential,
    priority: Option<EpicPriority>,
) -> anyhow::Result<bool> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let hash = token_hash(&format!(
        "{}\n{}",
        credential.account_id, credential.access_token
    ));
    if ACCEPTED_TOKEN.lock().as_deref() == Some(hash.as_str()) {
        return Ok(true);
    }
    let answer = transport::json(
        VERIFY_URL,
        Request::get(vec![
            ("Accept", "application/json".to_string()),
            ("User-Agent", EPIC_STORE_USER_AGENT.to_string()),
            (
                "Authorization",
                format!("bearer {}", credential.access_token),
            ),
        ]),
        request(priority),
    )
    .await;
    match answer {
        Ok(answer) => {
            // A body of `null` says nothing about the token (reading a field of it throws in the original).
            if answer.is_null() {
                return Err(anyhow::anyhow!(
                    "Cannot read properties of null (reading 'account_id')"
                ));
            }
            if let Some(Value::String(account_id)) = answer.get("account_id") {
                if *account_id != credential.account_id {
                    return Ok(false);
                }
            }
        }
        Err(err) => {
            if matches!(transport::http_status(&err), Some(401) | Some(403)) {
                return Ok(false);
            }
            return Err(err);
        }
    }
    *ACCEPTED_TOKEN.lock() = Some(hash);
    Ok(true)
}

/// An unlock date worth showing: a real time (Epic fills "0001-01-01" for none).
fn unlocked_at(when: Option<&str>) -> Option<String> {
    use chrono::Datelike;
    let when = when.filter(|w| !w.is_empty())?;
    let date = js_date_parse(when)?;
    if date.year() >= 2000 {
        Some(to_iso_string(&date))
    } else {
        None
    }
}

/// The definitions joined with the account's unlocks (by achievement name), in Epic's order. XP shows as points. A hidden
/// achievement keeps its texts: the list shows "Hidden" until it is unlocked.
pub fn map_epic_achievements(
    defs: &EpicDefinitions,
    player: &[EpicPlayerAchievement],
    url: Option<&str>,
) -> AchievementsInfo {
    let mut by_name: HashMap<&str, &EpicPlayerAchievement> = HashMap::new();
    for p in player {
        if p.unlocked || !by_name.contains_key(p.name.as_str()) {
            by_name.insert(p.name.as_str(), p);
        }
    }
    let mut earned: i64 = 0;
    let mut possible: i64 = 0;
    let list: Vec<AchievementsInfoListItem> = defs
        .achievements
        .iter()
        .map(|def| {
            let mine = by_name.get(def.name.as_str());
            let unlocked = mine.is_some_and(|m| m.unlocked);
            possible += def.xp.unwrap_or(0);
            if unlocked {
                earned += def.xp.unwrap_or(0);
            }
            let shown = if unlocked {
                def.unlocked_name.as_ref()
            } else {
                def.locked_name.as_ref()
            };
            let name = shown
                .or(def.unlocked_name.as_ref())
                .or(def.locked_name.as_ref())
                .unwrap_or(&def.name)
                .clone();
            let (description, icon) = if unlocked {
                (
                    def.unlocked_description
                        .clone()
                        .or_else(|| def.locked_description.clone()),
                    def.unlocked_icon
                        .clone()
                        .or_else(|| def.locked_icon.clone()),
                )
            } else {
                (
                    def.locked_description
                        .clone()
                        .or_else(|| def.unlocked_description.clone()),
                    def.locked_icon
                        .clone()
                        .or_else(|| def.unlocked_icon.clone()),
                )
            };
            AchievementsInfoListItem {
                id: def.name.clone(),
                name,
                description,
                unlocked,
                unlocked_at: if unlocked {
                    unlocked_at(mine.and_then(|m| m.unlock_date.as_deref()))
                } else {
                    None
                },
                icon,
                hidden: if def.hidden { Some(true) } else { None },
                points: def.xp,
                hardcore: None,
            }
        })
        .collect();
    let total_xp = match defs.xp {
        Some(xp) if xp > 0 => xp,
        _ => possible,
    };
    AchievementsInfo {
        provider: Some(AchievementsProvider::Epic),
        total: list.len() as i64,
        unlocked: list.iter().filter(|a| a.unlocked).count() as i64,
        points: if total_xp > 0 {
            Some(AchievementsInfoPoints {
                earned,
                total: total_xp,
            })
        } else {
            None
        },
        url: url.filter(|u| !u.is_empty()).map(str::to_string),
        list,
    }
}

/// What Epic says about one game's achievements for the signed-in account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum EpicRead {
    #[serde(rename = "list")]
    List { info: AchievementsInfo },
    /// Epic's definitions state the game has no achievements.
    #[serde(rename = "none")]
    None,
    /// Epic states a count but listed none: read again once played.
    #[serde(rename = "unknown")]
    Unknown,
    /// Not signed in to Epic in PlayOut, or Epic refused the account's token even after a refresh.
    #[serde(rename = "signed-out")]
    SignedOut,
}

impl EpicRead {
    /// The `kind` discriminant, as the original spells it.
    pub fn kind(&self) -> &'static str {
        match self {
            EpicRead::List { .. } => "list",
            EpicRead::None => "none",
            EpicRead::Unknown => "unknown",
            EpicRead::SignedOut => "signed-out",
        }
    }
}

/// The signed-in account; `refresh` asks Epic for a new access token first. `None`: signed out. Fails when the token
/// could not be refreshed (Epic's sign-in service out of reach): the scan waits and tries again.
pub type EpicCredentialFn =
    Arc<dyn Fn(bool) -> BoxFut<anyhow::Result<Option<EpicAccountCredential>>> + Send + Sync>;
/// `typeof epicAchievementDefinitions` (sandbox id, locale, priority), as a replaceable dependency.
pub type EpicDefinitionsFn = Arc<
    dyn Fn(String, String, EpicPriority) -> BoxFut<anyhow::Result<Option<EpicDefinitions>>>
        + Send
        + Sync,
>;
/// `typeof epicPlayerAchievements` (credential, sandbox id, priority), as a replaceable dependency.
pub type EpicPlayerFn = Arc<
    dyn Fn(
            EpicAccountCredential,
            String,
            EpicPriority,
        ) -> BoxFut<anyhow::Result<Option<Vec<EpicPlayerAchievement>>>>
        + Send
        + Sync,
>;
/// `typeof epicTokenAccepted`, as a replaceable dependency.
pub type EpicTokenAcceptedFn =
    Arc<dyn Fn(EpicAccountCredential, EpicPriority) -> BoxFut<anyhow::Result<bool>> + Send + Sync>;
/// Whether Epic's GraphQL service answers at all (sandbox id, priority).
pub type EpicServiceAnswersFn = Arc<dyn Fn(String, EpicPriority) -> BoxFut<bool> + Send + Sync>;

#[derive(Clone)]
pub struct EpicReadDeps {
    /// The signed-in account; `refresh` asks Epic for a new access token first. `None`: signed out. Fails when the
    /// token could not be refreshed (Epic's sign-in service out of reach): the scan waits and tries again.
    pub credential: EpicCredentialFn,
    pub definitions: Option<EpicDefinitionsFn>,
    pub player: Option<EpicPlayerFn>,
    /// Whether Epic accepts the token (asked when Epic gave no records).
    pub token_accepted: Option<EpicTokenAcceptedFn>,
    /// Whether Epic's GraphQL service answers at all (a public request), after a server error on the player query.
    pub service_answers: Option<EpicServiceAnswersFn>,
    pub locale: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// The game's page on the Epic store (https only), for the list's link.
    pub store_url: Option<String>,
}

impl EpicReadDeps {
    /// The dependencies with Epic's own requests: only the account is asked of the caller.
    pub fn new(credential: EpicCredentialFn) -> Self {
        EpicReadDeps {
            credential,
            definitions: None,
            player: None,
            token_accepted: None,
            service_answers: None,
            locale: None,
            store_url: None,
        }
    }
}

/// When a server error last made the token refresh (see SERVER_ERROR_REFRESH_MS).
static SERVER_ERROR_REFRESH_AT: AtomicI64 = AtomicI64::new(0);
/// Games in a row whose read met a server error (see SERVER_ERRORS_FOR_ALL).
static SERVER_ERRORS_IN_ROW: AtomicU32 = AtomicU32::new(0);

/// The token check said Epic does not accept the account's token.
#[derive(Debug, Clone, Default, thiserror::Error)]
#[error("Epic refused the access token")]
struct EpicTokenRefused;

/// Epic refused the token itself: a 401, GraphQL errors about authentication, or the token check said no.
fn token_refused(err: &anyhow::Error) -> bool {
    transport::http_status(err) == Some(401)
        || err
            .downcast_ref::<EpicGraphqlError>()
            .is_some_and(|e| e.auth)
        || err.downcast_ref::<EpicTokenRefused>().is_some()
}

/// Epic's service failed rather than answered: a 5xx, or an answer that is no JSON (an error page).
fn server_trouble(err: &anyhow::Error) -> bool {
    match transport::http_status(err) {
        Some(status) => {
            status >= 500
                || transport::http_message(err).is_some_and(|m| m.starts_with("invalid JSON"))
        }
        None => false,
    }
}

/// A failure every Epic game would meet, as an HttpError with status 0: the scan pauses as a whole with a growing wait
/// (scan_scheduler.rs shared_failure) instead of failing game by game. The original's text is kept for the log.
fn everyone_waits(what: &str, err: &anyhow::Error) -> HttpError {
    let message = format!("Epic {what}: {err}");
    transport::http_error(
        js_slice_start(&message, 300).to_string(),
        0,
        GRAPHQL_URL,
        None,
    )
}

/// The public definitions query answers (not from the cache): Epic's GraphQL service works.
async fn graphql_answers(sandbox_id: &str, priority: EpicPriority) -> bool {
    match graphql(
        DEFINITIONS_QUERY,
        &[("sandboxId", sandbox_id), ("locale", "en-US")],
        priority,
        None,
    )
    .await
    {
        Ok(answer) => {
            // `!!answer.data?.Achievement`
            let achievement = answer.get("data").and_then(|d| d.get("Achievement"));
            let truthy = match achievement {
                None | Some(Value::Null) | Some(Value::Bool(false)) => false,
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
                Some(_) => true,
            };
            !has_errors(&answer) && truthy
        }
        Err(_) => false,
    }
}

/// A server error of this game; several games in a row (or the service not answering at all) pause everything.
fn failed(err: anyhow::Error, down: bool) -> anyhow::Error {
    if !server_trouble(&err) {
        return err;
    }
    let in_row = SERVER_ERRORS_IN_ROW.fetch_add(1, Ordering::SeqCst) + 1;
    if down || in_row >= SERVER_ERRORS_FOR_ALL {
        everyone_waits("achievements service failed", &err).into()
    } else {
        err
    }
}

async fn credential_of(
    deps: &EpicReadDeps,
    refresh: bool,
) -> anyhow::Result<Option<EpicAccountCredential>> {
    match (deps.credential)(refresh).await {
        Ok(credential) => Ok(credential),
        // Not a sign-out: the token could not be refreshed now.
        Err(err) => Err(everyone_waits("sign-in could not be refreshed", &err).into()),
    }
}

/// The account's unlocks, with "no records" settled by the token check: only an accepted token makes it "nothing
/// unlocked".
async fn player_of(
    deps: &EpicReadDeps,
    credential: &EpicAccountCredential,
    sandbox_id: &str,
    priority: EpicPriority,
) -> anyhow::Result<Vec<EpicPlayerAchievement>> {
    let records = match &deps.player {
        Some(player) => player(credential.clone(), sandbox_id.to_string(), priority).await?,
        None => epic_player_achievements(credential, sandbox_id, Some(priority)).await?,
    };
    if let Some(records) = records {
        return Ok(records);
    }
    // No records: nothing unlocked, or a token Epic ignored. Only an accepted token makes it "nothing unlocked".
    let accepted = match &deps.token_accepted {
        Some(accepted) => accepted(credential.clone(), priority).await,
        None => epic_token_accepted(credential, Some(priority)).await,
    };
    let accepted = match accepted {
        Ok(accepted) => accepted,
        Err(err) => {
            return Err(if transport::http_status(&err).is_some() {
                everyone_waits("token check failed", &err).into()
            } else {
                err
            })
        }
    };
    if !accepted {
        return Err(EpicTokenRefused.into());
    }
    Ok(Vec::new())
}

/// One game's achievements with the signed-in Epic account. Throws when Epic could not be asked: a failure of this game
/// (the scan's backoff takes it), or an HttpError with status 0 when Epic is out of reach for every game (the token
/// could not be refreshed, the token check failed, or the GraphQL service failed for several games in a row or does not
/// answer at all): the whole scan pauses. A refused token is refreshed once; refused again, the account counts as signed
/// out.
pub async fn read_epic_achievements(
    sandbox_id: &str,
    deps: &EpicReadDeps,
    priority: Option<EpicPriority>,
) -> anyhow::Result<EpicRead> {
    let priority = priority.unwrap_or(GogPriority::Scan);
    let Some(mut credential) = credential_of(deps, false).await? else {
        return Ok(EpicRead::SignedOut);
    };
    let locale = deps
        .locale
        .as_ref()
        .map(|locale| locale())
        .unwrap_or_else(|| "en-US".to_string());
    let defs = match &deps.definitions {
        Some(definitions) => definitions(sandbox_id.to_string(), locale, priority).await,
        None => epic_achievement_definitions(sandbox_id, Some(&locale), Some(priority)).await,
    };
    let defs = match defs {
        Ok(defs) => defs,
        Err(err) => return Err(failed(err, false)),
    };
    let defs = match defs {
        Some(defs) if !defs.achievements.is_empty() => defs,
        other => {
            SERVER_ERRORS_IN_ROW.store(0, Ordering::SeqCst);
            return Ok(if other.is_some() {
                EpicRead::Unknown
            } else {
                EpicRead::None
            });
        }
    };
    let mut attempt = 0;
    let player = loop {
        let err = match player_of(deps, &credential, sandbox_id, priority).await {
            Ok(player) => break player,
            Err(err) => err,
        };
        if token_refused(&err) {
            if attempt > 0 {
                return Ok(EpicRead::SignedOut);
            }
            match credential_of(deps, true).await? {
                Some(fresh) => credential = fresh,
                None => return Ok(EpicRead::SignedOut),
            }
            attempt += 1;
            continue;
        }
        // Epic answers a token it does not accept with a 500 page too. A refresh is tried only when the service answers
        // a public request (not during an outage), and at most once a while (not once per game).
        if attempt == 0
            && server_trouble(&err)
            && now_ms() - SERVER_ERROR_REFRESH_AT.load(Ordering::SeqCst) > SERVER_ERROR_REFRESH_MS
        {
            let answers = match &deps.service_answers {
                Some(answers) => answers(sandbox_id.to_string(), priority).await,
                None => graphql_answers(sandbox_id, priority).await,
            };
            if !answers {
                return Err(failed(err, true));
            }
            SERVER_ERROR_REFRESH_AT.store(now_ms(), Ordering::SeqCst);
            match credential_of(deps, true).await? {
                Some(fresh) => credential = fresh,
                None => return Ok(EpicRead::SignedOut),
            }
            attempt += 1;
            continue;
        }
        return Err(failed(err, false));
    };
    SERVER_ERRORS_IN_ROW.store(0, Ordering::SeqCst);
    Ok(EpicRead::List {
        info: map_epic_achievements(&defs, &player, deps.store_url.as_deref()),
    })
}

/// An Epic store page (https on store.epicgames.com) to link the list to; `None` for anything else.
pub fn epic_store_url(link: &Value) -> Option<String> {
    let s = text(link)?;
    let url = url::Url::parse(&s).ok()?;
    if url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.to_lowercase() == "store.epicgames.com")
    {
        Some(url.to_string())
    } else {
        None
    }
}

/// Tests: forget the definitions read, the accepted token and the server-error state.
pub fn reset_epic_caches() {
    DEFINITIONS_CACHE.lock().clear();
    SERVER_ERROR_REFRESH_AT.store(0, Ordering::SeqCst);
    SERVER_ERRORS_IN_ROW.store(0, Ordering::SeqCst);
    *ACCEPTED_TOKEN.lock() = None;
}
