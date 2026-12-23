// IGDB covers by external id (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §2 and §13.7): one Apicalypse
// query per batch of 500 (`where external_games.uid = (...) & external_games.external_game_source = 1` for Steam
// appids, `where id = (...)` for games a scraper already matched) gives `cover.image_id`, and
// `images.igdb.com/.../t_cover_big_2x/<image_id>.jpg` (528x704) needs no auth. The Twitch client-credentials
// token is requested here the same way `igdb.rs` does, with the same safety margin.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::bail;
use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Settings};
use serde_json::Value;

use super::{id_of, js_truthy};
use crate::logger::Logger;
use crate::scrapers::http::{
    http_json, redact_url, HttpError, HttpErrorInfo, HttpOptions, Limiter, RateLimiter,
    RequestInit, USER_AGENT,
};
use crate::scrapers::igdb::{
    igdb_image_url, IGDB_BASE_URL, IGDB_LIMITER, IGDB_SCRAPER, TWITCH_TOKEN_URL,
};
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};
use crate::util::text::js_trim;

pub const IGDB_EXTERNAL_BATCH: usize = 500;
/// `external_games.external_game_source` of Steam.
const STEAM_SOURCE: i64 = 1;
const TOKEN_SAFETY_MS: f64 = 60_000.0;

const SOURCE_ID: ArtSourceId = ArtSourceId::IgdbExternal;

/// The Twitch token provider of [`IgdbExternalOptions::token`].
pub type IgdbTokenProvider =
    Arc<dyn Fn(Settings) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct IgdbExternalOptions {
    pub base_url: Option<String>,
    pub token_url: Option<String>,
    /// The token bucket; default `igdb.rs`'s `IGDB_LIMITER`, shared with the scraper (tests inject their own).
    pub limiter: Option<Arc<RateLimiter>>,
    /// The Twitch token provider; default the scraper's own (one token request per app), tests inject their own.
    pub token: Option<IgdbTokenProvider>,
    pub log: Option<Logger>,
}

/// A game of a batch, for [`igdb_queries`].
#[derive(Debug, Clone, Default)]
pub struct IgdbQueryGame {
    pub game_id: String,
    pub ids: ArtIds,
}

/// The two queries of a batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgdbQueries {
    pub by_steam: Option<String>,
    pub by_id: Option<String>,
}

/// `/^\d+$/`
fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `ids.steamAppId` when it is set (0 is no app id).
fn steam_app_id(ids: &ArtIds) -> Option<i64> {
    ids.steam_app_id.filter(|id| *id != 0)
}

/// Build the two queries of a batch: by Steam appid and by stored IGDB id. Exported for tests.
pub fn igdb_queries(games: &[IgdbQueryGame]) -> IgdbQueries {
    let uids: IndexSet<i64> = games.iter().filter_map(|g| steam_app_id(&g.ids)).collect();
    let igdb_ids: IndexSet<&str> = games
        .iter()
        .filter_map(|g| id_of(&g.ids.igdb_id))
        .filter(|id| all_digits(id))
        .collect();
    let fields = "fields cover.image_id,external_games.uid,external_games.external_game_source;";
    IgdbQueries {
        by_steam: if uids.is_empty() {
            None
        } else {
            Some(format!(
                "{fields} where external_games.uid = ({}) & external_games.external_game_source = {STEAM_SOURCE}; limit {IGDB_EXTERNAL_BATCH};",
                uids.iter()
                    .map(|u| format!("\"{u}\""))
                    .collect::<Vec<_>>()
                    .join(",")
            ))
        },
        by_id: if igdb_ids.is_empty() {
            None
        } else {
            Some(format!(
                "{fields} where id = ({}); limit {IGDB_EXTERNAL_BATCH};",
                igdb_ids.iter().copied().collect::<Vec<_>>().join(",")
            ))
        },
    }
}

/// Where the source's Twitch token comes from (TS `sharedToken` and `options.token`).
enum TokenSource {
    /// `options.token`: the caller's own provider.
    Provided(IgdbTokenProvider),
    /// The app: the scraper's token (and its login state).
    Scraper,
    /// A test that names its own token URL gets a token cache of its own.
    Own,
}

struct CachedToken {
    client_id: String,
    token: String,
    expires_at: i64,
}

/// The IGDB external-id source (`createIgdbExternalSource(options)`).
pub struct IgdbExternalSource {
    log: Option<Logger>,
    base_url: String,
    token_url: String,
    pub limiter: Arc<RateLimiter>,
    token_source: TokenSource,
    cached: Mutex<Option<CachedToken>>,
}

pub fn create_igdb_external_source(options: IgdbExternalOptions) -> IgdbExternalSource {
    // A test that names its own token URL gets a token cache of its own; the app shares the scraper's. An empty URL
    // names none.
    let token_url = options.token_url.filter(|url| !url.is_empty());
    let token_source = match (options.token, token_url.is_some()) {
        (Some(provider), _) => TokenSource::Provided(provider),
        (None, true) => TokenSource::Own,
        (None, false) => TokenSource::Scraper,
    };
    IgdbExternalSource {
        log: options.log,
        base_url: options
            .base_url
            .as_deref()
            .unwrap_or(IGDB_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        token_url: token_url.unwrap_or_else(|| TWITCH_TOKEN_URL.to_string()),
        limiter: options.limiter.unwrap_or_else(|| Arc::clone(&IGDB_LIMITER)),
        token_source,
        cached: Mutex::new(None),
    }
}

struct Credentials {
    client_id: String,
    client_secret: String,
}

fn credentials(settings: &Settings) -> Credentials {
    Credentials {
        client_id: js_trim(&settings.scrapers.igdb.client_id).to_string(),
        client_secret: js_trim(&settings.scrapers.igdb.client_secret).to_string(),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `String(row.id)` of a JSON number.
fn number_text(value: &Value) -> Option<String> {
    let n = value.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return Some(u.to_string());
    }
    let f = n.as_f64()?;
    if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        Some((f as i64).to_string())
    } else {
        Some(f.to_string())
    }
}

/// `row.cover?.image_id` when it is a non-empty text.
fn cover_image_id(row: &Value) -> Option<&str> {
    row.get("cover")?
        .get("image_id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

impl IgdbExternalSource {
    async fn token(&self, settings: &Settings) -> anyhow::Result<String> {
        match &self.token_source {
            TokenSource::Provided(provider) => return provider(settings.clone()).await,
            TokenSource::Scraper => return IGDB_SCRAPER.token(settings).await,
            TokenSource::Own => {}
        }
        let Credentials {
            client_id,
            client_secret,
        } = credentials(settings);
        {
            let cached = self.cached.lock();
            if let Some(cached) = cached.as_ref() {
                if cached.client_id == client_id && cached.expires_at > now_ms() {
                    return Ok(cached.token.clone());
                }
            }
        }
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &client_id)
            .append_pair("client_secret", &client_secret)
            .append_pair("grant_type", "client_credentials")
            .finish();
        let response = http_json::<Value>(
            &self.token_url,
            RequestInit {
                method: Some("POST".to_string()),
                headers: [(
                    "content-type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                )]
                .into_iter()
                .collect(),
                body: Some(body.into()),
                ..Default::default()
            },
            HttpOptions {
                log: self.log.clone(),
                ..Default::default()
            },
        )
        .await
        .map_err(anyhow::Error::from)?;
        let Some(access_token) = response
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
        else {
            return Err(HttpError::new(
                "igdb-external: token response without access_token".to_string(),
                HttpErrorInfo {
                    status: 0,
                    url: self.token_url.clone(),
                    ..Default::default()
                },
            )
            .into());
        };
        let expires_in = response
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let ttl = (expires_in * 1000.0 - TOKEN_SAFETY_MS).max(0.0);
        *self.cached.lock() = Some(CachedToken {
            client_id,
            token: access_token.clone(),
            expires_at: now_ms() + ttl as i64,
        });
        Ok(access_token)
    }

    async fn request(&self, settings: &Settings, url: &str, body: &str) -> anyhow::Result<Value> {
        let Credentials { client_id, .. } = credentials(settings);
        let token = self.token(settings).await?;
        http_json::<Value>(
            url,
            RequestInit {
                method: Some("POST".to_string()),
                headers: [
                    ("Client-ID", client_id),
                    ("Authorization", format!("Bearer {token}")),
                    ("accept", "application/json".to_string()),
                    ("user-agent", USER_AGENT.to_string()),
                ]
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
                body: Some(body.to_string().into()),
                ..Default::default()
            },
            HttpOptions {
                limiter: Some(Arc::clone(&self.limiter) as Arc<dyn Limiter>),
                retries: Some(1),
                log: self.log.clone(),
                ..Default::default()
            },
        )
        .await
        .map_err(anyhow::Error::from)
    }

    /// The rows of one Apicalypse query; none when the token or the request fails.
    async fn query(&self, settings: &Settings, body: &str) -> anyhow::Result<Vec<Value>> {
        let url = format!("{}/games", self.base_url);
        match self.request(settings, &url, body).await {
            Ok(Value::Array(rows)) => Ok(rows),
            // PORT-NOTE: TS iterated whatever JSON came back and failed on an answer that is no list; the same
            // failure, worded.
            Ok(_) => bail!("igdb-external: the answer is not a list"),
            Err(err) => {
                if let Some(log) = &self.log {
                    log.debug(format!("igdb-external: {}: {err}", redact_url(&url)));
                }
                Ok(Vec::new())
            }
        }
    }
}

fn land(out: &mut IndexMap<String, ArtCandidates>, game_ids: Option<&Vec<String>>, image_id: &str) {
    for game_id in game_ids.into_iter().flatten() {
        if out.contains_key(game_id) {
            continue;
        }
        let mut found = ArtCandidates::default();
        found.insert(
            ArtKind::Cover,
            vec![ArtCandidate {
                kind: ArtKind::Cover,
                source: SOURCE_ID,
                path: None,
                url: Some(igdb_image_url(image_id, "t_cover_big_2x", None)),
                width: Some(528),
                height: Some(704),
                policy: None,
            }],
        );
        out.insert(game_id.clone(), found);
    }
}

#[async_trait]
impl DirectArtSource for IgdbExternalSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    fn batch_size(&self) -> usize {
        IGDB_EXTERNAL_BATCH
    }

    fn has_id_for(&self, ids: &ArtIds) -> Option<bool> {
        Some(steam_app_id(ids).is_some() || id_of(&ids.igdb_id).is_some_and(all_digits))
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        let Credentials {
            client_id,
            client_secret,
        } = credentials(settings);
        if client_id.is_empty() || client_secret.is_empty() {
            return false;
        }
        // The app's lane shares the scraper's login: credentials Twitch refused are not set up (no request with
        // them).
        !(matches!(self.token_source, TokenSource::Scraper)
            && IGDB_SCRAPER.login_rejected(settings))
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        if !kinds.contains(&ArtKind::Cover) {
            return Ok(out);
        }
        let wanted: Vec<&ArtGame> = games
            .iter()
            .filter(|g| steam_app_id(&g.ids).is_some() || id_of(&g.ids.igdb_id).is_some())
            .collect();
        if wanted.is_empty() {
            return Ok(out);
        }
        let IgdbQueries { by_steam, by_id } = igdb_queries(
            &wanted
                .iter()
                .map(|g| IgdbQueryGame {
                    game_id: g.game.id.clone(),
                    ids: g.ids.clone(),
                })
                .collect::<Vec<_>>(),
        );
        let mut by_steam_id: HashMap<String, Vec<String>> = HashMap::new();
        let mut by_igdb_id: HashMap<String, Vec<String>> = HashMap::new();
        for g in &wanted {
            if let Some(app_id) = steam_app_id(&g.ids) {
                by_steam_id
                    .entry(app_id.to_string())
                    .or_default()
                    .push(g.game.id.clone());
            }
            if let Some(id) = id_of(&g.ids.igdb_id) {
                by_igdb_id
                    .entry(id.to_string())
                    .or_default()
                    .push(g.game.id.clone());
            }
        }
        if let Some(by_id) = by_id {
            for row in self.query(settings, &by_id).await? {
                let Some(id) = row.get("id").filter(|id| js_truthy(id)) else {
                    continue;
                };
                let (Some(id), Some(image_id)) = (number_text(id), cover_image_id(&row)) else {
                    continue;
                };
                land(&mut out, by_igdb_id.get(&id), image_id);
            }
        }
        if let Some(by_steam) = by_steam {
            for row in self.query(settings, &by_steam).await? {
                let Some(image_id) = cover_image_id(&row) else {
                    continue;
                };
                let externals = row.get("external_games").and_then(Value::as_array);
                for external in externals.into_iter().flatten() {
                    // `external.external_game_source ?? external.category`
                    let source = match external.get("external_game_source") {
                        None | Some(Value::Null) => external.get("category"),
                        found => found,
                    };
                    if source.and_then(Value::as_f64) != Some(STEAM_SOURCE as f64) {
                        continue;
                    }
                    let Some(uid) = external
                        .get("uid")
                        .and_then(Value::as_str)
                        .filter(|uid| !uid.is_empty())
                    else {
                        continue;
                    };
                    land(&mut out, by_steam_id.get(uid), image_id);
                }
            }
        }
        Ok(out)
    }
}
