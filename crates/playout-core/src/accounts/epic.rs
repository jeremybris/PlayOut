// Epic Games account: the Epic Games Launcher's own authorization-code flow (Playnite EpicAccountClient, legendary),
// library items + catalog bulk lookup for titles, art and filters (docs/research/store-accounts.md §2).
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ClientInfo, Game, OwnedGame, StoreSourceId};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::i18n::t_main;
use crate::scrapers::http::RequestInit;
use crate::util::google_drive::encode_uri_component;
use crate::util::text::{js_trim, remove_trademarks};

use super::api::{
    allowed_sites, api_json, form_body, from_account_tokens, iso_in_seconds, js_string,
    lenient_text, ms_until, refresh_failure, request_init, to_account_tokens, ApiCallOptions,
};
use super::types::{
    describe_error, AccountContext, AccountTokens, AuthPage, AuthPageContext, AuthWindow,
    InstallSpec, SessionExpiredError, StoreAccount,
};

/// base64 of `<client id>:<client secret>` of the public Epic Games Launcher client (id 34a02cf8f4414e29b15921876da36f9a).
const CLIENT_BASIC: &str =
    "MzRhMDJjZjhmNDQxNGUyOWIxNTkyMTg3NmRhMzZmOWE6ZGFhZmJjY2M3Mzc3NDUwMzlkZmZlNTNkOTRmYzc2Y2Y=";
/// Epic's sign-in page in the Launcher's own flow (Playnite, Heroic): no redirectUrl, which Epic now answers with
/// "Invalid Client: Redirect URL is not known to the client". With the Launcher's user agent, a signed-in page goes
/// to the Launcher's registered address, http://localhost/launcher/authorized?code=<code>, and the code is read
/// from there.
pub const EPIC_LOGIN_URL: &str = "https://www.epicgames.com/id/login?responseType=code";
/// Playnite: "needed otherwise captcha won't pass".
pub const EPIC_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) EpicGamesLauncher";
const ACCOUNT_HOST: &str = "https://account-public-service-prod03.ol.epicgames.com";
const CATALOG_HOST: &str = "https://catalog-public-service-prod06.ol.epicgames.com";
const LIBRARY_HOST: &str = "https://library-service.live.use1a.on.epicgames.com";
const TOKEN_URL: &str =
    "https://account-public-service-prod03.ol.epicgames.com/account/api/oauth/token";
/// Refresh this long before `expiresAt`.
const EXPIRY_MARGIN_MS: i64 = 60_000;
const CATALOG_BATCH: usize = 50;

/// `AccountTokens` of kind `oauth`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicTokens {
    /// Always `oauth`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// ISO.
    #[serde(default)]
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires_at: Option<String>,
    #[serde(default)]
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Whatever else the stored record holds (`AccountTokens` is an open record).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl EpicTokens {
    /// `tokens as EpicTokens`.
    pub fn from_account_tokens(tokens: &AccountTokens) -> anyhow::Result<Self> {
        from_account_tokens(tokens)
    }

    /// The record the token store keeps.
    pub fn to_account_tokens(&self) -> anyhow::Result<AccountTokens> {
        to_account_tokens(self)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EpicTokenResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(
        rename = "displayName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    #[serde(rename = "errorCode", default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(
        rename = "errorMessage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicLibraryRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub build_version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicLibraryResponseMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicLibraryPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_metadata: Option<EpicLibraryResponseMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<EpicLibraryRecord>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicKeyImage {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub image_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicCategory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicCustomAttribute {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub attribute_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicMainGameItem {
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicReleaseInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_added: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicCatalogItem {
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_images: Option<Vec<EpicKeyImage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<EpicCategory>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_attributes: Option<IndexMap<String, Option<EpicCustomAttribute>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_game_item: Option<EpicMainGameItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entitlement_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_info: Option<Vec<EpicReleaseInfo>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicPlaytimeEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_time: Option<f64>,
}

static ALPHANUMERIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]+$").expect("ALPHANUMERIC regex"));
static AUTHORIZED_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"localhost/launcher/authorized\?code=([A-Za-z0-9]+)")
        .expect("AUTHORIZED_CODE regex")
});
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://").expect("HTTP_URL regex"));
static DATE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4}-[0-9]{2}-[0-9]{2})").expect("DATE_PREFIX regex"));

fn non_empty(value: Option<&String>) -> Option<&String> {
    value.filter(|text| !text.is_empty())
}

/// `/id/api/redirect` renders JSON; Playnite regex-matches the code, PlayOut parses the JSON first.
pub fn parse_redirect_document(text: &str) -> Option<String> {
    let trimmed = js_trim(text);
    if let Ok(document) = serde_json::from_str::<Value>(trimmed) {
        // A JSON `null` has no properties to read (the TS catch); any other value simply lacks them.
        if !document.is_null() {
            if let Some(code) = document.get("authorizationCode").and_then(Value::as_str) {
                if ALPHANUMERIC.is_match(code) {
                    return Some(code.to_string());
                }
            }
            let redirect_url = match document.get("redirectUrl") {
                None | Some(Value::Null) => String::new(),
                Some(other) => js_string(other),
            };
            if let Some(from_url) = AUTHORIZED_CODE.captures(&redirect_url) {
                return Some(from_url[1].to_string());
            }
        }
    }
    AUTHORIZED_CODE
        .captures(trimmed)
        .map(|found| found[1].to_string())
}

pub fn map_token_response(
    data: &EpicTokenResponse,
    previous: Option<&EpicTokens>,
) -> anyhow::Result<EpicTokens> {
    let error_code = non_empty(data.error_code.as_ref());
    let access_token = non_empty(data.access_token.as_ref());
    let account_id = non_empty(data.account_id.as_ref());
    let (Some(access_token), Some(account_id), None) = (access_token, account_id, error_code)
    else {
        let message = non_empty(data.error_message.as_ref())
            .or(error_code)
            .cloned()
            .unwrap_or_else(|| t_main("mainAccounts.token.epic", None));
        anyhow::bail!(message);
    };
    let expires_at = match &data.expires_at {
        Some(expires_at) => expires_at.clone(),
        None => iso_in_seconds(data.expires_in.unwrap_or(8.0 * 3600.0))?,
    };
    let refresh_expires_at = match &data.refresh_expires_at {
        Some(refresh_expires_at) => Some(refresh_expires_at.clone()),
        None => data
            .refresh_expires
            .filter(|seconds| *seconds != 0.0 && !seconds.is_nan())
            .map(iso_in_seconds)
            .transpose()?,
    };
    Ok(EpicTokens {
        kind: "oauth".to_string(),
        access_token: access_token.clone(),
        refresh_token: data
            .refresh_token
            .clone()
            .or_else(|| previous.map(|p| p.refresh_token.clone()))
            .unwrap_or_default(),
        expires_at,
        refresh_expires_at,
        account_id: account_id.clone(),
        display_name: data
            .display_name
            .clone()
            .or_else(|| previous.and_then(|p| p.display_name.clone())),
        extra: IndexMap::new(),
    })
}

/// Playnite's pre-filter: no Unreal Engine namespace, no private sandboxes, an app name.
pub fn filter_library_records(records: &[EpicLibraryRecord]) -> Vec<EpicLibraryRecord> {
    records
        .iter()
        .filter(|r| {
            r.app_name
                .as_deref()
                .is_some_and(|name| !js_trim(name).is_empty())
                && r.namespace.as_deref() != Some("ue")
                && r.sandbox_type.as_deref().unwrap_or("").to_uppercase() != "PRIVATE"
                && non_empty(r.catalog_item_id.as_ref()).is_some()
                && non_empty(r.namespace.as_ref()).is_some()
        })
        .cloned()
        .collect()
}

const SKIP_CATEGORIES: [&str; 4] = ["digitalextras", "plugins", "plugins/engine", "mods"];

/// Why a catalog item is not an installable game of its own (Playnite + lutris rules), or `None` when it is one.
pub fn catalog_skip_reason(item: &EpicCatalogItem) -> Option<String> {
    let paths: Vec<String> = item
        .categories
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|c| c.path.as_deref().unwrap_or("").to_lowercase())
        .collect();
    if !paths.iter().any(|p| p == "applications") {
        return Some("not an application".to_string());
    }
    for p in &paths {
        if SKIP_CATEGORIES.contains(&p.as_str()) {
            return Some(p.clone());
        }
    }
    if item.main_game_item.is_some() && !paths.iter().any(|p| p == "addons/launchable") {
        return Some("add-on of another game".to_string());
    }
    if item
        .entitlement_type
        .as_deref()
        .unwrap_or("")
        .to_uppercase()
        == "AUDIENCE"
    {
        return Some("audience entitlement".to_string());
    }
    let attr = |name: &str| -> String {
        let value = item
            .custom_attributes
            .as_ref()
            .and_then(|attrs| {
                attrs
                    .iter()
                    .find(|(key, _)| key.to_lowercase() == name.to_lowercase())
            })
            .and_then(|(_, attribute)| attribute.as_ref()?.value.as_deref())
            .unwrap_or("")
            .to_lowercase();
        js_trim(&value).to_string()
    };
    if attr("ThirdPartyManagedApp") == "the ea app" {
        return Some("managed by the EA app".to_string());
    }
    if attr("partnerLinkType") == "ubisoft" {
        return Some("managed by Ubisoft Connect".to_string());
    }
    if !attr("ListingIdentifier").is_empty() {
        return Some("Fab listing".to_string());
    }
    None
}

fn key_image(item: &EpicCatalogItem, image_type: &str) -> Option<String> {
    let url = item
        .key_images
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|k| {
            k.image_type.as_deref() == Some(image_type) && non_empty(k.url.as_ref()).is_some()
        })
        .and_then(|k| k.url.clone())?;
    HTTP_URL.is_match(&url).then_some(url)
}

pub fn map_catalog_item(record: &EpicLibraryRecord, item: &EpicCatalogItem) -> OwnedGame {
    let app_name = js_trim(record.app_name.as_deref().unwrap_or("")).to_string();
    let item_title = item.title.as_deref().map(js_trim).unwrap_or("");
    let title = remove_trademarks(if item_title.is_empty() {
        app_name.as_str()
    } else {
        item_title
    });
    let cover = key_image(item, "DieselGameBoxTall");
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("epicAppName".to_string(), json!(app_name));
    extra.insert(
        "epicNamespace".to_string(),
        json!(record.namespace.clone().unwrap_or_default()),
    );
    extra.insert(
        "epicCatalogItemId".to_string(),
        json!(record.catalog_item_id.clone().unwrap_or_default()),
    );
    let mut game = OwnedGame {
        external_id: app_name.clone(),
        title,
        cover_url: cover.map(|cover| format!("{cover}?w=600&h=900&resize=1")),
        hero_url: key_image(item, "DieselGameBox"),
        logo_url: key_image(item, "DieselGameBoxLogo"),
        developer: item
            .developer
            .as_deref()
            .map(js_trim)
            .filter(|developer| !developer.is_empty())
            .map(str::to_string),
        extra: Some(extra),
        ..OwnedGame::default()
    };
    let release_info = item.release_info.as_deref().unwrap_or(&[]);
    let released = release_info
        .iter()
        .find(|r| r.app_id.as_deref() == Some(app_name.as_str()))
        .and_then(|r| r.date_added.as_deref())
        .or_else(|| release_info.first().and_then(|r| r.date_added.as_deref()));
    if let Some(date) = DATE_PREFIX.captures(released.unwrap_or("")) {
        game.release_date = Some(date[1].to_string());
    }
    game
}

/// The sites the sign-in window may show.
pub const EPIC_SITES: [&str; 1] = ["epicgames.com"];

/// The authorization code from the Launcher's redirect address (`http://localhost/launcher/authorized?code=…`),
/// which Epic sends a signed-in sign-in page to; `None` for any other address. Nothing listens there: the sign-in
/// window blocks the navigation and only reads the code from it.
pub fn launcher_redirect_code(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host != "localhost" && host != "127.0.0.1" {
        return None;
    }
    if parsed.path().to_lowercase().trim_end_matches('/') != "/launcher/authorized" {
        return None;
    }
    let code = parsed
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    ALPHANUMERIC.is_match(&code).then_some(code)
}

/// Only Epic's own redirect document is parsed for the code, never a look-alike path on another host.
pub fn is_redirect_page(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed.host_str().unwrap_or("").to_lowercase() == "www.epicgames.com"
        && parsed.path().to_lowercase().starts_with("/id/api/redirect")
}

pub fn epic_install_uri(app_name: &str) -> String {
    format!(
        "com.epicgames.launcher://apps/{}?action=install",
        encode_uri_component(app_name)
    )
}

async fn post_token(body: String) -> anyhow::Result<EpicTokenResponse> {
    api_json::<EpicTokenResponse>(
        TOKEN_URL,
        request_init(
            Some("POST"),
            &[
                ("Authorization", &format!("basic {CLIENT_BASIC}")),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            Some(body),
        ),
        ApiCallOptions::with_auth_statuses("Epic Games", &[400, 401, 403]),
    )
    .await
}

fn bearer(tokens: &EpicTokens) -> RequestInit {
    request_init(
        None,
        &[("Authorization", &format!("bearer {}", tokens.access_token))],
        None,
    )
}

/// JavaScript's `Math.round`.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

async fn fetch_library(tokens: &EpicTokens) -> anyhow::Result<Vec<EpicLibraryRecord>> {
    let mut records: Vec<EpicLibraryRecord> = Vec::new();
    let mut cursor: Option<String> = None;
    for _page in 0..200 {
        let mut url = url::Url::parse(&format!("{LIBRARY_HOST}/library/api/public/items"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("includeMetadata", "true");
            query.append_pair("platform", "Windows");
            if let Some(cursor) = cursor.as_deref() {
                query.append_pair("cursor", cursor);
            }
        }
        let data: EpicLibraryPage = api_json(
            url.as_str(),
            bearer(tokens),
            ApiCallOptions::store("Epic Games"),
        )
        .await?;
        records.extend(data.records.unwrap_or_default());
        cursor = data
            .response_metadata
            .and_then(|m| m.next_cursor)
            .filter(|c| !c.is_empty());
        if cursor.is_none() {
            break;
        }
    }
    Ok(filter_library_records(&records))
}

async fn fetch_catalog(
    tokens: &EpicTokens,
    records: &[EpicLibraryRecord],
    ctx: &AccountContext,
) -> anyhow::Result<HashMap<String, EpicCatalogItem>> {
    let mut items: HashMap<String, EpicCatalogItem> = HashMap::new();
    let mut by_namespace: IndexMap<String, Vec<String>> = IndexMap::new();
    for r in records {
        let namespace = r.namespace.clone().unwrap_or_default();
        let catalog_item_id = r.catalog_item_id.clone().unwrap_or_default();
        let list = by_namespace.entry(namespace).or_default();
        if !list.contains(&catalog_item_id) {
            list.push(catalog_item_id);
        }
    }
    for (namespace, ids) in &by_namespace {
        for batch in ids.chunks(CATALOG_BATCH) {
            let mut url = url::Url::parse(&format!(
                "{CATALOG_HOST}/catalog/api/shared/namespace/{}/bulk/items",
                encode_uri_component(namespace)
            ))?;
            {
                let mut query = url.query_pairs_mut();
                for id in batch {
                    query.append_pair("id", id);
                }
                query.append_pair("country", "US");
                query.append_pair("locale", "en-US");
                query.append_pair("includeMainGameDetails", "true");
            }
            // A failed batch would make every record in it "skipped" and drop its games from the owned list, so
            // the whole import fails instead and the previous list stays (retried on the next import).
            let answer = api_json::<IndexMap<String, Option<EpicCatalogItem>>>(
                url.as_str(),
                bearer(tokens),
                ApiCallOptions::store("Epic Games"),
            )
            .await;
            match answer {
                Ok(data) => {
                    for (id, item) in data {
                        // A `null` entry is an item Epic no longer has: its record is skipped like a missing one.
                        if let Some(item) = item {
                            items.insert(format!("{namespace}:{id}"), item);
                        }
                    }
                }
                Err(err) => {
                    if err.downcast_ref::<SessionExpiredError>().is_some() {
                        return Err(err);
                    }
                    let described = describe_error(&err);
                    ctx.log.warn(format!(
                        "epic: catalog lookup failed for {namespace}: {described}"
                    ));
                    // `new Error(message, { cause: err })`.
                    return Err(err.context(format!("Epic catalog lookup failed: {described}")));
                }
            }
        }
    }
    Ok(items)
}

async fn fetch_playtime(
    tokens: &EpicTokens,
    ctx: &AccountContext,
) -> anyhow::Result<HashMap<String, i64>> {
    let mut minutes: HashMap<String, i64> = HashMap::new();
    let answer = api_json::<Value>(
        &format!(
            "{LIBRARY_HOST}/library/api/public/playtime/account/{}/all",
            encode_uri_component(&tokens.account_id)
        ),
        bearer(tokens),
        // Optional data: the quick retries, not the owned import's slow ones.
        ApiCallOptions::store("Epic Games").optional_call(),
    )
    .await;
    match answer {
        Ok(data) => {
            for entry in data.as_array().map(Vec::as_slice).unwrap_or(&[]) {
                let artifact_id = entry
                    .get("artifactId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let total_time = entry.get("totalTime").and_then(Value::as_f64);
                if let (Some(artifact_id), Some(total_time)) = (artifact_id, total_time) {
                    minutes.insert(artifact_id.to_string(), js_round(total_time / 60.0) as i64);
                }
            }
        }
        Err(err) => {
            if err.downcast_ref::<SessionExpiredError>().is_some() {
                return Err(err);
            }
            ctx.log.debug(format!(
                "epic: playtime unavailable: {}",
                describe_error(&err)
            ));
        }
    }
    Ok(minutes)
}

/// What the sign-in page's navigation callback gives: the authorization code, once there is one.
type CodeCapture = futures::future::BoxFuture<'static, anyhow::Result<Option<String>>>;

/// The Epic Games Launcher's `StoreAccount`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EpicAccount;

pub fn create_epic_account() -> EpicAccount {
    EpicAccount
}

impl EpicAccount {
    /// The part of `refresh` whose failures go through `refresh_failure`.
    async fn refreshed(&self, t: &EpicTokens) -> anyhow::Result<AccountTokens> {
        let data = post_token(form_body(&[
            ("grant_type", Some("refresh_token")),
            ("refresh_token", Some(&t.refresh_token)),
            ("token_type", Some("eg1")),
        ]))
        .await?;
        map_token_response(&data, Some(t))?.to_account_tokens()
    }
}

#[async_trait]
impl StoreAccount for EpicAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Epic
    }

    fn store_name(&self) -> String {
        "Epic Games Launcher".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.epic", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let code = win
            .run(AuthPage::<String> {
                url: EPIC_LOGIN_URL.to_string(),
                user_agent: Some(EPIC_USER_AGENT.to_string()),
                allowed_sites: allowed_sites(&EPIC_SITES),
                on_navigate: Some(Arc::new(|ctx: AuthPageContext| -> CodeCapture {
                    Box::pin(async move {
                        // The Launcher's redirect address carries the code (read before the window blocks the
                        // navigation).
                        if let Some(from_redirect) = launcher_redirect_code(&ctx.url) {
                            return Ok(Some(from_redirect));
                        }
                        // Older flow: Epic's JSON redirect document, should Epic send the page there.
                        if !ctx.loaded || !is_redirect_page(&ctx.url) {
                            return Ok(None);
                        }
                        let text = ctx
                            .execute_javascript("document.body ? document.body.innerText : \"\"")
                            .await?;
                        // `text ?? ''`.
                        let text = match &text {
                            Value::Null => String::new(),
                            other => js_string(other),
                        };
                        Ok(parse_redirect_document(&text))
                    })
                })),
                ..AuthPage::default()
            })
            .await?;
        let Some(code) = code.filter(|code| !code.is_empty()) else {
            return Ok(None);
        };
        let data = post_token(form_body(&[
            ("grant_type", Some("authorization_code")),
            ("code", Some(&code)),
            ("token_type", Some("eg1")),
        ]))
        .await?;
        Ok(Some(map_token_response(&data, None)?.to_account_tokens()?))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let t = EpicTokens::from_account_tokens(tokens)?;
        if ms_until(&t.expires_at).is_some_and(|left| left > EXPIRY_MARGIN_MS) {
            return Ok(Some(tokens.clone()));
        }
        if t.refresh_token.is_empty() {
            return Ok(None);
        }
        match self.refreshed(&t).await {
            Ok(fresh) => Ok(Some(fresh)),
            Err(err) => refresh_failure(err, "epic", &ctx.log),
        }
    }

    async fn display_name(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        let t = EpicTokens::from_account_tokens(tokens)?;
        if let Some(display_name) = non_empty(t.display_name.as_ref()) {
            return Ok(Some(display_name.clone()));
        }
        let answer = api_json::<Value>(
            &format!(
                "{ACCOUNT_HOST}/account/api/public/account/{}",
                encode_uri_component(&t.account_id)
            ),
            bearer(&t),
            ApiCallOptions::store("Epic Games"),
        )
        .await;
        match answer {
            Ok(data) => Ok(data
                .get("displayName")
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)),
            Err(err) => {
                ctx.log.debug(format!(
                    "epic: account lookup failed: {}",
                    describe_error(&err)
                ));
                Ok(None)
            }
        }
    }

    async fn fetch_owned(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let t = EpicTokens::from_account_tokens(tokens)?;
        let records = fetch_library(&t).await?;
        let catalog = fetch_catalog(&t, &records, ctx).await?;
        let playtime = fetch_playtime(&t, ctx).await?;
        let mut owned: Vec<OwnedGame> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut skipped = 0usize;
        for record in &records {
            let app_name = record.app_name.as_deref().unwrap_or("");
            let key = js_trim(app_name).to_lowercase();
            if seen.contains(&key) {
                continue;
            }
            let item = catalog.get(&format!(
                "{}:{}",
                record.namespace.as_deref().unwrap_or(""),
                record.catalog_item_id.as_deref().unwrap_or("")
            ));
            let Some(item) = item else {
                skipped += 1;
                continue;
            };
            if let Some(reason) = catalog_skip_reason(item) {
                skipped += 1;
                ctx.log
                    .debug(format!("epic: {app_name}: skipped, {reason}"));
                continue;
            }
            seen.insert(key);
            let mut game = map_catalog_item(record, item);
            if let Some(minutes) = playtime.get(&game.external_id).filter(|m| **m != 0) {
                game.store_playtime_minutes = Some(*minutes);
            }
            owned.push(game);
        }
        ctx.log.info(format!(
            "epic: {} owned game(s), {skipped} library items skipped",
            owned.len()
        ));
        Ok(owned)
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        if !client.installed {
            return None;
        }
        let app_name = game
            .extra
            .as_ref()
            .and_then(|extra| extra.get("epicAppName"))
            .filter(|value| !value.is_null())
            .map(js_string)
            .unwrap_or_else(|| game.external_id.clone());
        let app_name = js_trim(&app_name);
        if app_name.is_empty() {
            return None;
        }
        Some(InstallSpec::Uri {
            uri: epic_install_uri(app_name),
        })
    }

    fn install_error(&self, _game: &Game, client: &ClientInfo) -> Option<String> {
        Some(if client.installed {
            t_main("mainAccounts.install.epicNoId", None)
        } else {
            t_main("mainAccounts.install.epicMissing", None)
        })
    }
}

/// The TS module's `epicAccount` singleton.
pub static EPIC_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_epic_account()));

/// `epicAccount`: the shared instance.
pub fn epic_account() -> Arc<dyn StoreAccount> {
    EPIC_ACCOUNT.clone()
}
