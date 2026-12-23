// GOG account: the Galaxy client's OAuth code flow (minigalaxy / lutris / heroic-gogdl) and the account's
// getFilteredProducts listing (docs/research/store-accounts.md §3). Installs go through GOG Galaxy's command line
// when it runs, else its protocol.
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ClientInfo, Game, OwnedGame, StoreSourceId};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::i18n::t_main;
use crate::scrapers::http::RequestInit;
use crate::util::google_drive::encode_uri_component;
use crate::util::text::{js_trim, remove_trademarks};

use super::api::{
    allowed_sites, api_json, form_body, from_account_tokens, iso_in_seconds, js_number_string,
    js_string, lenient_count, lenient_flag, lenient_text, manual_redirect, ms_until,
    on_navigate_sync, refresh_failure, request_init, to_account_tokens, ApiCallOptions,
};
use super::types::{
    describe_error, AccountContext, AccountTokens, AuthPage, AuthWindow, InstallSpec, StoreAccount,
};

pub use super::types::SessionExpiredError;

const CLIENT_ID: &str = "46899977096215655";
const CLIENT_SECRET: &str = "9d85c43b1482497dbbce61f6e4aa173a433796eeae2ca8c5f6129f2dc4de46d9";
const REDIRECT_URI: &str = "https://embed.gog.com/on_login_success?origin=client";
/// `client_id` and the redirect URI (`encodeURIComponent`) are the constants above, written out because a Rust
/// `const` cannot be computed from them.
pub const GOG_LOGIN_URL: &str = "https://auth.gog.com/auth?client_id=46899977096215655&redirect_uri=https%3A%2F%2Fembed.gog.com%2Fon_login_success%3Forigin%3Dclient&response_type=code&layout=client2";
const TOKEN_URL: &str = "https://auth.gog.com/token";
const PRODUCTS_URL: &str = "https://embed.gog.com/account/getFilteredProducts";
const EXPIRY_MARGIN_MS: i64 = 60_000;
/// ~1 request per second on the account listing (minigalaxy's pace).
const PAGE_DELAY_MS: u64 = 1_000;
pub const GALAXY_PROCESS: &str = "GalaxyClient";

/// `AccountTokens` of kind `oauth`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GogTokens {
    /// Always `oauth`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Whatever else the stored record holds (`AccountTokens` is an open record).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl GogTokens {
    /// `tokens as GogTokens`.
    pub fn from_account_tokens(tokens: &AccountTokens) -> anyhow::Result<Self> {
        from_account_tokens(tokens)
    }

    /// The record the token store keeps.
    pub fn to_account_tokens(&self) -> anyhow::Result<AccountTokens> {
        to_account_tokens(self)
    }
}

/// A text the API may also send as a number (`user_id`); `null` is none.
fn text_or_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        other => Some(js_string(&other)),
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogTokenResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(
        default,
        deserialize_with = "text_or_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_description: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GogProductRow {
    /// A number or a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `//images-N.gog-statics.com/<hash>`, no extension.
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub image: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_game: Option<bool>,
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_movie: Option<bool>,
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_hidden: Option<bool>,
    /// `{ date }`, a string, or `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GogProductsPage {
    #[serde(
        default,
        deserialize_with = "lenient_count",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient_count",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_pages: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient_count",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_products: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub products: Option<Vec<GogProductRow>>,
}

static GOG_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|\.)gog\.com$").expect("GOG_HOST regex"));
static CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("CODE regex"));
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://").expect("HTTP_URL regex"));
static DATE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4}-[0-9]{2}-[0-9]{2})").expect("DATE_PREFIX regex"));
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+$").expect("DIGITS regex"));

fn non_empty(value: Option<&String>) -> Option<&String> {
    value.filter(|text| !text.is_empty())
}

/// The `code` of the client redirect; GOG sometimes sends `https://gog.com:80`-style hosts, so only the path counts.
pub fn code_from_redirect(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !GOG_HOST.is_match(parsed.host_str().unwrap_or(""))
        || !parsed.path().starts_with("/on_login_success")
    {
        return None;
    }
    let code = parsed
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())?;
    CODE.is_match(&code).then_some(code)
}

pub fn map_token_response(
    data: &GogTokenResponse,
    previous: Option<&GogTokens>,
) -> anyhow::Result<GogTokens> {
    let error = non_empty(data.error.as_ref());
    let (Some(access_token), None) = (non_empty(data.access_token.as_ref()), error) else {
        let message = non_empty(data.error_description.as_ref())
            .or(error)
            .cloned()
            .unwrap_or_else(|| t_main("mainAccounts.token.gog", None));
        anyhow::bail!(message);
    };
    let user_id = data
        .user_id
        .clone()
        .or_else(|| previous.map(|p| p.user_id.clone()))
        .filter(|id| !id.is_empty());
    let Some(user_id) = user_id else {
        anyhow::bail!(t_main("mainAccounts.token.gogUser", None));
    };
    Ok(GogTokens {
        kind: "oauth".to_string(),
        access_token: access_token.clone(),
        refresh_token: data
            .refresh_token
            .clone()
            .or_else(|| previous.map(|p| p.refresh_token.clone()))
            .unwrap_or_default(),
        expires_at: iso_in_seconds(data.expires_in.unwrap_or(3600.0))?,
        user_id,
        username: previous.and_then(|p| p.username.clone()),
        extra: IndexMap::new(),
    })
}

/// `//images-4.gog-statics.com/<hash>` -> the vertical cover (formatter from Heroic / the GOG web client).
pub fn gog_image_url(image: Option<&str>, formatter: &str) -> Option<String> {
    let image = image.filter(|image| !image.is_empty())?;
    let base = if image.starts_with("//") {
        format!("https:{image}")
    } else {
        image.to_string()
    };
    if !HTTP_URL.is_match(&base) {
        return None;
    }
    Some(format!("{base}{formatter}.jpg"))
}

fn release_date_of(row: &GogProductRow) -> Option<String> {
    let raw = match row.release_date.as_ref() {
        Some(Value::String(text)) => text.clone(),
        // `row.releaseDate?.date`, then handed to a regex (which reads any value as its text).
        Some(other) => match other.get("date") {
            None | Some(Value::Null) => String::new(),
            Some(date) => js_string(date),
        },
        None => String::new(),
    };
    DATE_PREFIX.captures(&raw).map(|found| found[1].to_string())
}

/// Keep base games only (`isGame && !isMovie`); DLC never appears in the listing. Games the user hid in their
/// gog.com library are imported too, with `extra.gogHidden` set, so the hidden sync can hide them in PlayOut
/// (every listed game carries the flag, so un-hiding on gog.com clears it on the next import).
pub fn map_gog_products(rows: &[GogProductRow]) -> Vec<OwnedGame> {
    let mut out: Vec<OwnedGame> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let id = match row.id.as_ref() {
            None | Some(Value::Null) => String::new(),
            Some(id) => js_string(id),
        };
        let id = js_trim(&id).to_string();
        if !DIGITS.is_match(&id) || seen.contains(&id) {
            continue;
        }
        if row.is_game == Some(false) || row.is_movie == Some(true) {
            continue;
        }
        let title = remove_trademarks(js_trim(row.title.as_deref().unwrap_or("")));
        if title.is_empty() {
            continue;
        }
        seen.insert(id.clone());
        let mut extra: IndexMap<String, Value> = IndexMap::new();
        extra.insert("gogProductId".to_string(), json!(id));
        extra.insert("gogHidden".to_string(), json!(row.is_hidden == Some(true)));
        out.push(OwnedGame {
            external_id: id,
            title,
            cover_url: gog_image_url(row.image.as_deref(), "_glx_vertical_cover"),
            hero_url: gog_image_url(row.image.as_deref(), "_1600"),
            release_date: release_date_of(row),
            extra: Some(extra),
            ..OwnedGame::default()
        });
    }
    out
}

/// The token endpoint takes the client pair and the code / refresh token in a POST body, never in the query string:
/// an HttpError embeds its URL, and a refresh token in a log line would hand over the account.
fn token_request(params: &[(&str, &str)]) -> RequestInit {
    let mut fields: Vec<(&str, Option<&str>)> = vec![
        ("client_id", Some(CLIENT_ID)),
        ("client_secret", Some(CLIENT_SECRET)),
    ];
    fields.extend(params.iter().map(|(key, value)| (*key, Some(*value))));
    request_init(
        Some("POST"),
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(form_body(&fields)),
    )
}

/// The sites the sign-in window may show.
pub const GOG_SITES: [&str; 1] = ["gog.com"];

fn bearer(tokens: &GogTokens) -> RequestInit {
    // The listing answers a login redirect (302) for a dead session; `manual` turns that into a status we can read.
    manual_redirect(request_init(
        None,
        &[("Authorization", &format!("Bearer {}", tokens.access_token))],
        None,
    ))
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// The options of [`create_gog_account`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreateGogAccountOptions {
    pub page_delay_ms: Option<u64>,
}

/// GOG Galaxy's `StoreAccount`.
#[derive(Debug, Clone, Copy)]
pub struct GogAccount {
    page_delay_ms: u64,
}

pub fn create_gog_account(options: CreateGogAccountOptions) -> GogAccount {
    GogAccount {
        page_delay_ms: options.page_delay_ms.unwrap_or(PAGE_DELAY_MS),
    }
}

impl GogAccount {
    async fn fetch_page(&self, tokens: &GogTokens, page: u64) -> anyhow::Result<GogProductsPage> {
        api_json::<GogProductsPage>(
            &format!("{PRODUCTS_URL}?mediaType=1&page={page}"),
            bearer(tokens),
            ApiCallOptions::with_auth_statuses("GOG", &[301, 302, 401, 403]),
        )
        .await
    }

    /// The part of `refresh` whose failures go through `refresh_failure`.
    async fn refreshed(&self, t: &GogTokens) -> anyhow::Result<AccountTokens> {
        let data = api_json::<GogTokenResponse>(
            TOKEN_URL,
            token_request(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &t.refresh_token),
            ]),
            ApiCallOptions::with_auth_statuses("GOG", &[400, 401, 403]),
        )
        .await?;
        map_token_response(&data, Some(t))?.to_account_tokens()
    }
}

#[async_trait]
impl StoreAccount for GogAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Gog
    }

    fn store_name(&self) -> String {
        "GOG Galaxy".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.gog", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let code = win
            .run(AuthPage::<String> {
                url: GOG_LOGIN_URL.to_string(),
                allowed_sites: allowed_sites(&GOG_SITES),
                on_navigate: Some(on_navigate_sync(|ctx| code_from_redirect(&ctx.url))),
                ..AuthPage::default()
            })
            .await?;
        let Some(code) = code.filter(|code| !code.is_empty()) else {
            return Ok(None);
        };
        let data = api_json::<GogTokenResponse>(
            TOKEN_URL,
            token_request(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
            ]),
            ApiCallOptions::with_auth_statuses("GOG", &[400, 401, 403]),
        )
        .await?;
        Ok(Some(map_token_response(&data, None)?.to_account_tokens()?))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let t = GogTokens::from_account_tokens(tokens)?;
        if ms_until(&t.expires_at).is_some_and(|left| left > EXPIRY_MARGIN_MS) {
            return Ok(Some(tokens.clone()));
        }
        if t.refresh_token.is_empty() {
            return Ok(None);
        }
        match self.refreshed(&t).await {
            Ok(fresh) => Ok(Some(fresh)),
            Err(err) => refresh_failure(err, "gog", &ctx.log),
        }
    }

    async fn display_name(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        let t = GogTokens::from_account_tokens(tokens)?;
        if let Some(username) = non_empty(t.username.as_ref()) {
            return Ok(Some(username.clone()));
        }
        let answer = api_json::<Value>(
            &format!(
                "https://users.gog.com/users/{}",
                encode_uri_component(&t.user_id)
            ),
            request_init(
                None,
                &[("Authorization", &format!("Bearer {}", t.access_token))],
                None,
            ),
            ApiCallOptions::store("GOG"),
        )
        .await;
        match answer {
            Ok(data) => Ok(data
                .get("username")
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)),
            Err(err) => {
                ctx.log
                    .debug(format!("gog: user lookup failed: {}", describe_error(&err)));
                Ok(None)
            }
        }
    }

    async fn fetch_owned(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let t = GogTokens::from_account_tokens(tokens)?;
        let mut rows: Vec<GogProductRow> = Vec::new();
        let first = self.fetch_page(&t, 1).await?;
        rows.extend(first.products.unwrap_or_default());
        let total_pages = first.total_pages.unwrap_or(1.0).min(500.0);
        let mut page: u64 = 2;
        while (page as f64) <= total_pages {
            sleep(self.page_delay_ms).await;
            let data = self.fetch_page(&t, page).await?;
            rows.extend(data.products.unwrap_or_default());
            page += 1;
        }
        let owned = map_gog_products(&rows);
        ctx.log.info(format!(
            "gog: {} owned game(s) ({} listed)",
            owned.len(),
            first
                .total_products
                .map(js_number_string)
                .unwrap_or_else(|| rows.len().to_string())
        ));
        Ok(owned)
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        let id = game
            .extra
            .as_ref()
            .and_then(|extra| extra.get("gogProductId"))
            .filter(|value| !value.is_null())
            .map(js_string)
            .unwrap_or_else(|| game.external_id.clone());
        let id = js_trim(&id);
        let path = client.path.as_deref().filter(|path| !path.is_empty());
        let (true, true, Some(path)) = (DIGITS.is_match(id), client.installed, path) else {
            return None;
        };
        // Playnite's UseAutomaticGameInstalls: the command only when the client core is running (checked by the
        // install service through `requires_process`), then the game view 2.5 s later; else the game view alone.
        Some(InstallSpec::Exec {
            file: path.to_string(),
            args: vec![format!("/gameId={id}"), "/command=installGame".to_string()],
            requires_process: Some(GALAXY_PROCESS.to_string()),
            follow_up_uri: Some(format!("goggalaxy://openGameView/{id}")),
            follow_up_delay_ms: Some(2_500),
        })
    }

    fn install_error(&self, _game: &Game, client: &ClientInfo) -> Option<String> {
        Some(if client.installed {
            t_main("mainAccounts.install.gogNoId", None)
        } else {
            t_main("mainAccounts.install.gogMissing", None)
        })
    }
}

/// The TS module's `gogAccount` singleton.
pub static GOG_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_gog_account(CreateGogAccountOptions::default())));

/// `gogAccount`: the shared instance.
pub fn gog_account() -> Arc<dyn StoreAccount> {
    GOG_ACCOUNT.clone()
}
