// EA app account (experimental): the ea.com web session plus the bearer token the site's own SPA attaches to its
// Juno GraphQL calls (Jeshibu's EaLibrary flow). Owned games come from the `getPreloadedOwnedGames` persisted query;
// the legacy offer lookup gives the content id the installed-games provider uses (docs/research/store-accounts.md §6).
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use playout_shared::types::{ClientInfo, Game, OwnedGame, StoreSourceId};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::i18n::t_main;
use crate::util::google_drive::encode_uri_component;
use crate::util::text::{js_trim, remove_trademarks};

use super::api::{
    allowed_sites, api_json, from_account_tokens, js_string, lenient_count, lenient_text, now_iso,
    on_navigate_sync, request_init, to_account_tokens, ApiCallOptions,
};
use super::types::{
    AccountContext, AccountTokens, AuthPage, AuthRequestDetails, AuthWindow, InstallSpec,
    SessionExpiredError, StoreAccount, StoreUnavailableError,
};

pub const EA_LOGIN_URL: &str = "https://www.ea.com/login";
const EA_HOME_URL: &str = "https://www.ea.com/";
const TOKEN_PAGE_URL: &str = "https://www.ea.com/sales/deals";
const GRAPHQL_URL: &str = "https://service-aggregation-layer.juno.ea.com/graphql";
const GRAPHQL_FILTER: &str = "https://service-aggregation-layer.juno.ea.com/graphql*";
const OWNED_HASH: &str = "779f1cd1355699752e20c0b3877847f4e3010ef5de131c248e98f8eff84f0718";
/// The SPA attaches its token to its first GraphQL call within a few seconds; Jeshibu gives up after 5 s.
const TOKEN_CAPTURE_TIMEOUT_MS: u64 = 8_000;
const LEGACY_BATCH: usize = 50;

/// `AccountTokens` of kind `cookie`, with the bearer the SPA last sent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaTokens {
    /// Always `cookie`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub signed_in_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    /// Whatever else the stored record holds (`{ ...t }` keeps it).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl EaTokens {
    /// `tokens as EaTokens`.
    pub fn from_account_tokens(tokens: &AccountTokens) -> anyhow::Result<Self> {
        from_account_tokens(tokens)
    }

    /// The record the token store keeps.
    pub fn to_account_tokens(&self) -> anyhow::Result<AccountTokens> {
        to_account_tokens(self)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaBaseItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_launcher: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaGameProductUser {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownership_methods: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub initial_entitlement_date: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaProduct {
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_item: Option<EaBaseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_product_user: Option<EaGameProductUser>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaOwnedItem {
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_offer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<EaProduct>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaGraphqlErrorExtensions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaGraphqlError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<EaGraphqlErrorExtensions>,
}

/// `Array.isArray(items) ? items : undefined`.
fn list_or_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<EaOwnedItem>>, D::Error> {
    match Value::deserialize(deserializer)? {
        items @ Value::Array(_) => serde_json::from_value(items)
            .map(Some)
            .map_err(serde::de::Error::custom),
        _ => Ok(None),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaOwnedGameProducts {
    /// The cursor of the next page (a string; a number is read as its text), `null` / absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Value>,
    #[serde(
        default,
        deserialize_with = "lenient_count",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_count: Option<f64>,
    /// `None` for anything that is not a list (`Array.isArray`): the answer then holds no owned list.
    #[serde(
        default,
        deserialize_with = "list_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub items: Option<Vec<EaOwnedItem>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaOwnedMe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_game_products: Option<EaOwnedGameProducts>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaOwnedData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<EaOwnedMe>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaOwnedResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<EaOwnedData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<EaGraphqlError>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaLegacyOffer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_check_override: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaLegacyData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_offers: Option<Vec<Option<EaLegacyOffer>>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EaLegacyResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<EaLegacyData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<EaGraphqlError>>,
}

/// GraphQL answers errors with HTTP 200. The merge deletes owned-only records the list leaves out, so any error
/// means the import stops here: a game whose lookup failed must not look like a game the user no longer owns.
fn throw_on_graphql_errors(errors: Option<&[EaGraphqlError]>) -> anyhow::Result<()> {
    let Some(errors) = errors.filter(|errors| !errors.is_empty()) else {
        return Ok(());
    };
    let unauthenticated = errors
        .iter()
        .any(|e| e.extensions.as_ref().and_then(|x| x.code.as_deref()) == Some("UNAUTHENTICATED"));
    if unauthenticated {
        return Err(SessionExpiredError::new("EA").into());
    }
    Err(StoreUnavailableError::new(
        &t_main("mainAccounts.unavailable.eaSite", None),
        Some(errors[0].message.as_deref().unwrap_or("GraphQL error")),
    )
    .into())
}

/// How the account holds a game: a purchase, Game Pass or EA Play.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EaOwnership {
    #[serde(rename = "owned")]
    Owned,
    #[serde(rename = "gamepass")]
    Gamepass,
    #[serde(rename = "eaplay")]
    Eaplay,
}

impl EaOwnership {
    pub const fn as_str(&self) -> &'static str {
        match self {
            EaOwnership::Owned => "owned",
            EaOwnership::Gamepass => "gamepass",
            EaOwnership::Eaplay => "eaplay",
        }
    }
}

impl std::fmt::Display for EaOwnership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EaOwnership {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "owned" => Ok(EaOwnership::Owned),
            "gamepass" => Ok(EaOwnership::Gamepass),
            "eaplay" => Ok(EaOwnership::Eaplay),
            other => Err(anyhow::anyhow!("unknown EaOwnership: {other}")),
        }
    }
}

/// EA Play / Game Pass / purchase: kept as a class in `extra.eaOwnership`.
pub fn ownership_class(methods: Option<&[String]>) -> EaOwnership {
    let list: Vec<String> = methods
        .unwrap_or(&[])
        .iter()
        .map(|m| m.to_uppercase())
        .collect();
    if list.iter().any(|m| m == "XGP_VAULT") {
        return EaOwnership::Gamepass;
    }
    if list
        .iter()
        .any(|m| m.contains("VAULT") || m.contains("SUBSCRIPTION"))
    {
        return EaOwnership::Eaplay;
    }
    EaOwnership::Owned
}

pub fn owned_games_url(next: &str) -> String {
    let variables = json!({
        "isMac": false,
        "addFieldsToPreloadGames": true,
        "locale": "en",
        "limit": 500,
        "next": next,
        "type": ["DIGITAL_FULL_GAME", "PACKAGED_FULL_GAME"],
        "entitlementEnabled": true,
        "storefronts": ["EA", "STEAM", "EPIC"],
        "ownershipMethods": [
            "UNKNOWN",
            "ASSOCIATION",
            "PURCHASE",
            "REDEMPTION",
            "GIFT_RECEIPT",
            "ENTITLEMENT_GRANT",
            "DIRECT_ENTITLEMENT",
            "PRE_ORDER_PURCHASE",
            "VAULT",
            "XGP_VAULT",
            "STEAM",
            "STEAM_VAULT",
            "STEAM_SUBSCRIPTION",
            "EPIC",
            "EPIC_VAULT",
            "EPIC_SUBSCRIPTION"
        ],
        "platforms": ["PC"]
    });
    let extensions = json!({ "persistedQuery": { "version": 1, "sha256Hash": OWNED_HASH } });
    let mut url = url::Url::parse(GRAPHQL_URL).expect("GRAPHQL_URL");
    url.query_pairs_mut()
        .append_pair("operationName", "getPreloadedOwnedGames")
        .append_pair("variables", &variables.to_string())
        .append_pair("extensions", &extensions.to_string());
    url.to_string()
}

const LEGACY_QUERY: &str = "query getLegacyCatalogDefs($offerIds: [String!]!, $locale: Locale) { legacyOffers(offerIds: $offerIds, locale: $locale) { offerId: id contentId basePlatform installCheckOverride executePathOverride installationDirectory softwareId downloadPackageType dipManifestRelativePath displayName } }";

fn non_empty(value: Option<&String>) -> Option<&String> {
    value.filter(|text| !text.is_empty())
}

/// Base games only (`DIGITAL_FULL_GAME` already excludes DLC; launchers and non-base items are dropped here).
pub fn filter_owned_items(items: &[EaOwnedItem]) -> Vec<EaOwnedItem> {
    items
        .iter()
        .filter(|item| {
            let product = item.product.as_ref();
            let base = product.and_then(|p| p.base_item.as_ref());
            if non_empty(item.origin_offer_id.as_ref()).is_none()
                || non_empty(product.and_then(|p| p.name.as_ref())).is_none()
            {
                return false;
            }
            if base.and_then(|b| b.is_launcher) == Some(true) {
                return false;
            }
            base.and_then(|b| b.game_type.as_deref())
                .unwrap_or("BASE_GAME")
                .to_uppercase()
                == "BASE_GAME"
        })
        .cloned()
        .collect()
}

/// What [`map_ea_owned`] returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MapEaOwnedResult {
    pub owned: Vec<OwnedGame>,
    pub skipped: Vec<String>,
}

/// One OwnedGame per content id. Items whose legacy offer has no content id cannot be matched to the provider's
/// installed records and are skipped (returned in `skipped` for the log); an empty `installCheckOverride` marks a
/// Steam/Epic-storefront entitlement the EA app cannot install itself (`extra.eaManagedElsewhere`).
pub fn map_ea_owned(
    items: &[EaOwnedItem],
    offers: &HashMap<String, EaLegacyOffer>,
) -> MapEaOwnedResult {
    let mut owned: IndexMap<String, OwnedGame> = IndexMap::new();
    let mut skipped: Vec<String> = Vec::new();
    for item in filter_owned_items(items) {
        // The filter kept only items with an offer id and a product name.
        let origin_offer_id = item.origin_offer_id.clone().unwrap_or_default();
        let product = item.product.clone().unwrap_or_default();
        let name = product.name.clone().unwrap_or_default();
        let offer = offers.get(&origin_offer_id);
        let content_id = offer
            .and_then(|o| o.content_id.as_deref())
            .map(js_trim)
            .filter(|id| !id.is_empty());
        let Some(content_id) = content_id else {
            skipped.push(name);
            continue;
        };
        if owned.contains_key(content_id) {
            continue;
        }
        let mut extra: IndexMap<String, Value> = IndexMap::new();
        extra.insert("contentId".to_string(), json!(content_id));
        extra.insert("eaOfferId".to_string(), json!(origin_offer_id));
        extra.insert(
            "eaOwnership".to_string(),
            json!(ownership_class(
                product
                    .game_product_user
                    .as_ref()
                    .and_then(|u| u.ownership_methods.as_deref())
            )
            .as_str()),
        );
        if let Some(software_id) = non_empty(offer.and_then(|o| o.software_id.as_ref())) {
            extra.insert("eaSoftwareId".to_string(), json!(software_id));
        }
        if let Some(slug) = non_empty(product.game_slug.as_ref()) {
            extra.insert("eaSlug".to_string(), json!(slug));
        }
        let install_check = offer
            .and_then(|o| o.install_check_override.as_deref())
            .map(js_trim)
            .unwrap_or("");
        if install_check.is_empty() {
            extra.insert("eaManagedElsewhere".to_string(), json!(true));
        }
        owned.insert(
            content_id.to_string(),
            OwnedGame {
                external_id: content_id.to_string(),
                title: remove_trademarks(js_trim(&name)),
                extra: Some(extra),
                ..OwnedGame::default()
            },
        );
    }
    MapEaOwnedResult {
        owned: owned.into_values().collect(),
        skipped,
    }
}

/// The sites the sign-in window may show (EA's sign-in lives on accounts.ea.com / signin.ea.com).
pub const EA_SITES: [&str; 2] = ["ea.com", "origin.com"];

static LOGIN_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/login(/|$)").expect("LOGIN_PATH regex"));
static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^Bearer[\s\u{FEFF}]+([^\s\u{FEFF}]+)$").expect("BEARER regex")
});

/// The SPA sent the user to sign in: the cookie session is gone.
pub fn is_ea_login_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    host == "signin.ea.com"
        || host == "accounts.ea.com"
        || (host.ends_with("ea.com") && LOGIN_PATH.is_match(parsed.path()))
}

/// What the token page gave.
enum Minted {
    Token(String),
    Dead,
}

/// The bearer, `None` when the page redirected to the sign-in (dead session); fails when nothing was seen.
async fn mint_token(ctx: &AccountContext) -> anyhow::Result<Option<String>> {
    let outcome = ctx
        .hidden
        .run(AuthPage::<Minted> {
            url: TOKEN_PAGE_URL.to_string(),
            timeout_ms: Some(TOKEN_CAPTURE_TIMEOUT_MS),
            allowed_sites: allowed_sites(&EA_SITES),
            request_filter: Some(vec![GRAPHQL_FILTER.to_string()]),
            on_navigate: Some(on_navigate_sync(|page| {
                is_ea_login_url(&page.url).then_some(Minted::Dead)
            })),
            on_request: Some(Arc::new(|details: &AuthRequestDetails| {
                let auth = details
                    .request_headers
                    .as_ref()
                    .and_then(|headers| headers.get("authorization"))?;
                let found = BEARER.captures(auth)?;
                Some(Minted::Token(found[1].to_string()))
            })),
            ..AuthPage::default()
        })
        .await?;
    match outcome {
        None => Err(StoreUnavailableError::new(
            &t_main("mainAccounts.unavailable.eaSite", None),
            Some(&t_main("mainAccounts.unavailable.noBearer", None)),
        )
        .into()),
        Some(Minted::Dead) => Ok(None),
        Some(Minted::Token(token)) => Ok(Some(token)),
    }
}

async fn fetch_legacy_offers(
    token: &str,
    offer_ids: &[String],
) -> anyhow::Result<HashMap<String, EaLegacyOffer>> {
    let mut out: HashMap<String, EaLegacyOffer> = HashMap::new();
    for batch in offer_ids.chunks(LEGACY_BATCH) {
        let body = json!({
            "query": LEGACY_QUERY,
            "operationName": "getLegacyCatalogDefs",
            "variables": { "locale": "DEFAULT", "offerIds": batch }
        });
        let data: EaLegacyResponse = api_json(
            GRAPHQL_URL,
            request_init(
                Some("POST"),
                &[
                    ("Content-Type", "application/json"),
                    ("Authorization", &format!("Bearer {token}")),
                ],
                Some(body.to_string()),
            ),
            ApiCallOptions::store("EA"),
        )
        .await?;
        throw_on_graphql_errors(data.errors.as_deref())?;
        let offers = data.data.and_then(|d| d.legacy_offers).unwrap_or_default();
        // A single null entry can be a delisted offer; a batch with no offers at all is a failed answer.
        if offers.is_empty() {
            return Err(StoreUnavailableError::new(
                &t_main("mainAccounts.unavailable.eaSite", None),
                Some(&t_main("mainAccounts.unavailable.noLegacyOffers", None)),
            )
            .into());
        }
        for offer in offers.into_iter().flatten() {
            if let Some(offer_id) = non_empty(offer.offer_id.as_ref()).cloned() {
                out.insert(offer_id, offer);
            }
        }
    }
    Ok(out)
}

/// The EA app's `StoreAccount`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EaAccount;

pub fn create_ea_account() -> EaAccount {
    EaAccount
}

/// `game.extra?.[key]`, `null` being nothing.
fn extra_value<'a>(game: &'a Game, key: &str) -> Option<&'a Value> {
    game.extra
        .as_ref()
        .and_then(|extra| extra.get(key))
        .filter(|value| !value.is_null())
}

fn managed_elsewhere(game: &Game) -> bool {
    extra_value(game, "eaManagedElsewhere") == Some(&Value::Bool(true))
}

#[async_trait]
impl StoreAccount for EaAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Ea
    }

    fn store_name(&self) -> String {
        "EA app".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.ea", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let ok = win
            .run(AuthPage::<bool> {
                url: EA_LOGIN_URL.to_string(),
                allowed_sites: allowed_sites(&EA_SITES),
                on_navigate: Some(on_navigate_sync(|ctx| {
                    (ctx.url == EA_HOME_URL || ctx.url == EA_HOME_URL[..EA_HOME_URL.len() - 1])
                        .then_some(true)
                })),
                ..AuthPage::default()
            })
            .await?;
        if ok != Some(true) {
            return Ok(None);
        }
        let tokens = EaTokens {
            kind: "cookie".to_string(),
            signed_in_at: now_iso(),
            ..EaTokens::default()
        };
        Ok(Some(tokens.to_account_tokens()?))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let Some(token) = mint_token(ctx).await?.filter(|token| !token.is_empty()) else {
            return Ok(None);
        };
        let t = EaTokens::from_account_tokens(tokens)?;
        let next = EaTokens {
            kind: "cookie".to_string(),
            token: Some(token),
            captured_at: Some(now_iso()),
            ..t
        };
        Ok(Some(next.to_account_tokens()?))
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
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let t = EaTokens::from_account_tokens(tokens)?;
        let Some(token) = t.token.filter(|token| !token.is_empty()) else {
            return Err(SessionExpiredError::new("EA").into());
        };
        let mut items: Vec<EaOwnedItem> = Vec::new();
        let mut next: Option<String> = Some("0".to_string());
        for _page in 0..50 {
            let Some(cursor) = next.take() else {
                break;
            };
            let data: EaOwnedResponse = api_json(
                &owned_games_url(&cursor),
                request_init(None, &[("Authorization", &format!("Bearer {token}"))], None),
                ApiCallOptions::store("EA"),
            )
            .await?;
            throw_on_graphql_errors(data.errors.as_deref())?;
            let products = data
                .data
                .and_then(|d| d.me)
                .and_then(|me| me.owned_game_products);
            let Some((page_items, page_next)) =
                products.and_then(|p| p.items.map(|items| (items, p.next)))
            else {
                return Err(StoreUnavailableError::new(
                    &t_main("mainAccounts.unavailable.eaSite", None),
                    Some(&t_main("mainAccounts.unavailable.noOwnedList", None)),
                )
                .into());
            };
            items.extend(page_items);
            next = page_next
                .filter(|value| !value.is_null())
                .map(|value| js_string(&value));
        }
        let offer_ids: Vec<String> = filter_owned_items(&items)
            .into_iter()
            .filter_map(|item| item.origin_offer_id)
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect();
        let offers = fetch_legacy_offers(&token, &offer_ids).await?;
        let MapEaOwnedResult { owned, skipped } = map_ea_owned(&items, &offers);
        if !skipped.is_empty() {
            ctx.log.info(format!(
                "ea: {} item(s) without a content id skipped",
                skipped.len()
            ));
        }
        ctx.log.info(format!(
            "ea: {} owned game(s) ({} items)",
            owned.len(),
            items.len()
        ));
        Ok(owned)
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        if !client.installed || managed_elsewhere(game) {
            return None;
        }
        // `game/download` only ever installs; `game/launch` would start a game the EA app already has when
        // PlayOut's record is stale (installed in the EA app since the last scan). The account import always knows
        // the offer id.
        let offer_id = extra_value(game, "eaOfferId")
            .map(js_string)
            .unwrap_or_default();
        let offer_id = js_trim(&offer_id);
        if !offer_id.is_empty() {
            return Some(InstallSpec::Uri {
                uri: format!(
                    "origin2://game/download?offerId={}",
                    encode_uri_component(offer_id)
                ),
            });
        }
        let content_id = extra_value(game, "contentId")
            .map(js_string)
            .unwrap_or_else(|| game.external_id.clone());
        let content_id = js_trim(&content_id);
        if content_id.is_empty() || content_id.starts_with("path:") {
            return None;
        }
        Some(InstallSpec::Uri {
            uri: format!(
                "origin2://game/launch/?offerIds={}",
                encode_uri_component(content_id)
            ),
        })
    }

    fn install_error(&self, game: &Game, client: &ClientInfo) -> Option<String> {
        if !client.installed {
            return Some(t_main("mainAccounts.install.eaMissing", None));
        }
        if managed_elsewhere(game) {
            return Some(t_main("mainAccounts.install.otherStore", None));
        }
        Some(t_main("mainAccounts.install.eaNoId", None))
    }
}

/// The TS module's `eaAccount` singleton.
pub static EA_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_ea_account()));

/// `eaAccount`: the shared instance.
pub fn ea_account() -> Arc<dyn StoreAccount> {
    EA_ACCOUNT.clone()
}
