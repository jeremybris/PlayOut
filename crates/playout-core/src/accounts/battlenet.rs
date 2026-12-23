// Battle.net account: the cookie session of account.battle.net (Playnite BattleNetAccountClient). There is no token to
// store; the partition's cookies are the credential and the `/api/*` JSON documents are read through a hidden
// window on that partition. Owned titles map to products through resources/systems/battlenet-products.json
// (docs/research/store-accounts.md §5).
use std::path::Path;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{deserialize_some, ClientInfo, Game, OwnedGame, StoreSourceId};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::read_json;
use crate::util::text::js_trim;

use super::api::{
    allowed_sites, from_account_tokens, js_number_string, js_string, js_truthy, lenient_text,
    load_json_via_window, now_iso, on_navigate_sync, to_account_tokens,
};
use super::types::{
    AccountContext, AccountTokens, AuthPage, AuthWindow, InstallSpec, SessionExpiredError,
    StoreAccount, StoreUnavailableError,
};

pub const BATTLENET_LOGIN_URL: &str =
    "https://account.battle.net/oauth2/authorization/account-settings";
const API_URL: &str = "https://account.battle.net/api/";
const GAMES_URL: &str = "https://account.battle.net/api/games-and-subs";
const CLASSIC_URL: &str = "https://account.battle.net/api/classic-games";

/// `AccountTokens` of kind `cookie`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetTokens {
    /// Always `cookie`.
    pub kind: String,
    #[serde(default)]
    pub signed_in_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Whatever else the stored record holds (`{ ...tokens }` keeps it).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// The art of a product row.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetProductMedia {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// The product table rows this importer needs (the provider's `BattlenetProduct` plus `apiId`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetProductRow {
    pub code: String,
    pub uid: String,
    pub name: String,
    /// `default` or `classic`.
    ///
    /// PORT-NOTE: kept as the text of the table: the TypeScript never checked it when it read the table, so a row
    /// with another value stays a row (it is neither a default nor a classic product).
    #[serde(rename = "type", default)]
    pub product_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<BattlenetProductMedia>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetGameAccount {
    /// A number or a string; absent (`None`) is not the same as `null`.
    #[serde(
        default,
        deserialize_with = "deserialize_some",
        skip_serializing_if = "Option::is_none"
    )]
    pub title_id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localized_game_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_account_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GamesAndSubs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_accounts: Option<Vec<BattlenetGameAccount>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetClassicGame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localized_game_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regional_game_franchise_icon_filename: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClassicGames {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classic_games: Option<Vec<BattlenetClassicGame>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountApi {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticated: Option<Value>,
    /// A string or a number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<Value>,
}

static SIGNED_IN_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://account\.battle\.net(/|/overview/?)?(\?.*)?$")
        .expect("SIGNED_IN_URL regex")
});
static DEAD_OAUTH_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://oauth\.battle\.net/authorize").expect("DEAD_OAUTH_URL regex")
});
static DEAD_LOGIN_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://account\.battle\.net/login").expect("DEAD_LOGIN_URL regex")
});
// Written out instead of `(?i)`, which would also take the letters that only Unicode folds to `k` and `s`.
static UID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_]+$").expect("UID regex"));

/// Sign-in is complete once the account site shows the overview (or its root).
pub fn is_signed_in_url(url: &str) -> bool {
    SIGNED_IN_URL.is_match(url)
}

pub fn is_dead_session_url(url: &str) -> bool {
    DEAD_OAUTH_URL.is_match(url) || DEAD_LOGIN_URL.is_match(url)
}

fn string_field(row: &Value, name: &str) -> Option<String> {
    row.get(name).and_then(Value::as_str).map(str::to_string)
}

/// A table row as the importer reads it; `None` for an entry without a text `code`, `uid` and `name`.
fn product_row(row: &Value) -> Option<BattlenetProductRow> {
    if !row.is_object() {
        return None;
    }
    let code = string_field(row, "code")?;
    let uid = string_field(row, "uid")?;
    let name = string_field(row, "name")?;
    let api_id = row.get("apiId").and_then(|id| {
        id.as_i64()
            .or_else(|| id.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64))
    });
    let media = row
        .get("media")
        .filter(|m| m.is_object())
        .map(|m| BattlenetProductMedia {
            cover: string_field(m, "cover"),
            hero: string_field(m, "hero"),
            logo: string_field(m, "logo"),
            icon: string_field(m, "icon"),
        });
    Some(BattlenetProductRow {
        code,
        uid,
        name,
        product_type: string_field(row, "type").unwrap_or_default(),
        api_id,
        media,
    })
}

pub async fn load_product_rows(resources_dir: &Path, log: &Logger) -> Vec<BattlenetProductRow> {
    let file = resources_dir.join("battlenet-products.json");
    let data = read_json::<Value>(&file).await;
    let products = data
        .as_ref()
        .and_then(|d| d.get("products"))
        .and_then(Value::as_array);
    let Some(products) = products else {
        log.error(format!(
            "battlenet: product table missing or invalid at {}",
            file.display()
        ));
        return Vec::new();
    };
    products.iter().filter_map(product_row).collect()
}

fn owned_from_product(product: &BattlenetProductRow) -> OwnedGame {
    let media = product.media.clone().unwrap_or_default();
    let mut extra = IndexMap::new();
    extra.insert("uid".to_string(), json!(product.uid));
    // A row without a type has none here either (TS: `undefined`, which JSON leaves out).
    if !product.product_type.is_empty() {
        extra.insert(
            "battlenetProductType".to_string(),
            json!(product.product_type),
        );
    }
    OwnedGame {
        external_id: product.code.clone(),
        title: product.name.clone(),
        cover_url: media.cover,
        hero_url: media.hero,
        logo_url: media.logo,
        icon_url: media.icon,
        extra: Some(extra),
        ..OwnedGame::default()
    }
}

/// JavaScript's `Number(value)` for a `titleId` (a number or a numeric string).
fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => {
            let text = js_trim(text);
            if text.is_empty() {
                return 0.0;
            }
            let lower = text.to_ascii_lowercase();
            for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
                if let Some(digits) = lower.strip_prefix(prefix) {
                    return u64::from_str_radix(digits, radix)
                        .map(|n| n as f64)
                        .unwrap_or(f64::NAN);
                }
            }
            match text {
                "Infinity" | "+Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                // Rust also reads "inf", "nan" and "infinity", which JavaScript does not.
                _ if text
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')) =>
                {
                    text.parse::<f64>().unwrap_or(f64::NAN)
                }
                _ => f64::NAN,
            }
        }
        Some(Value::Array(_)) | Some(Value::Object(_)) => f64::NAN,
    }
}

/// What [`map_battlenet_owned`] returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MapBattlenetOwnedResult {
    pub owned: Vec<OwnedGame>,
    pub unknown: Vec<String>,
}

/// games-and-subs + classic-games -> OwnedGame[]: one entry per product (several WoW accounts collapse), `titleId`
/// resolved through the table's `apiId` (first match wins for the shared AUKS/PNTA id), classic titles by icon name
/// (two Diablo II entries mean Lord of Destruction, two Warcraft III entries The Frozen Throne). Unknown ids are
/// reported in `unknown` for one log line.
pub fn map_battlenet_owned(
    games: Option<&GamesAndSubs>,
    classic: Option<&ClassicGames>,
    products: &[BattlenetProductRow],
) -> MapBattlenetOwnedResult {
    let mut owned: IndexMap<String, OwnedGame> = IndexMap::new();
    let mut unknown: Vec<String> = Vec::new();
    let accounts = games
        .and_then(|g| g.game_accounts.as_deref())
        .unwrap_or(&[]);
    for account in accounts {
        let api_id = js_number(account.title_id.as_ref());
        if !api_id.is_finite() {
            continue;
        }
        let product = products.iter().find(|p| {
            p.product_type == "default" && p.api_id.is_some_and(|id| id as f64 == api_id)
        });
        let Some(product) = product else {
            unknown.push(format!(
                "{} ({})",
                account.localized_game_name.as_deref().unwrap_or("?"),
                js_number_string(api_id)
            ));
            continue;
        };
        if !owned.contains_key(&product.code) {
            owned.insert(product.code.clone(), owned_from_product(product));
        }
    }
    let mut d2 = 0usize;
    let mut w3 = 0usize;
    let classic_games = classic
        .and_then(|c| c.classic_games.as_deref())
        .unwrap_or(&[]);
    for game in classic_games {
        let icon = game
            .regional_game_franchise_icon_filename
            .as_deref()
            .unwrap_or("")
            .to_lowercase();
        if icon.contains("diablo-ii") {
            d2 += 1;
        } else if icon.contains("warcraft-iii") {
            w3 += 1;
        } else {
            unknown.push(format!(
                "{} (classic)",
                game.localized_game_name.as_deref().unwrap_or("?")
            ));
        }
    }
    let classic_code = |base: &'static str, expansion: &'static str, count: usize| {
        if count >= 2 {
            Some(expansion)
        } else if count == 1 {
            Some(base)
        } else {
            None
        }
    };
    for code in [classic_code("D2", "D2X", d2), classic_code("W3", "W3X", w3)] {
        let Some(code) = code else {
            continue;
        };
        let product = products
            .iter()
            .find(|p| p.code.to_uppercase() == code.to_uppercase());
        if let Some(product) = product {
            if !owned.contains_key(&product.code) {
                owned.insert(product.code.clone(), owned_from_product(product));
            }
        }
    }
    MapBattlenetOwnedResult {
        owned: owned.into_values().collect(),
        unknown,
    }
}

/// The client command Playnite's BnetInstallController / the GOG plugin send: the install dialog pre-selected.
pub fn battlenet_install_spec(client_exe: &str, uid: &str) -> InstallSpec {
    InstallSpec::Exec {
        file: client_exe.to_string(),
        args: vec!["--install".to_string(), format!("--game={uid}")],
        requires_process: None,
        follow_up_uri: None,
        follow_up_delay_ms: None,
    }
}

async fn read_account_api(hidden: &dyn AuthWindow) -> anyhow::Result<Option<AccountApi>> {
    load_json_via_window::<AccountApi>(hidden, API_URL, Some("Battle.net")).await
}

/// The sites the sign-in window may show.
pub const BATTLENET_SITES: [&str; 2] = ["battle.net", "blizzard.com"];

/// The product table as it is now.
pub type BattlenetProducts = Arc<dyn Fn() -> Vec<BattlenetProductRow> + Send + Sync>;

pub struct BattlenetAccount {
    products: BattlenetProducts,
}

pub fn create_battlenet_account(
    products: impl Fn() -> Vec<BattlenetProductRow> + Send + Sync + 'static,
) -> BattlenetAccount {
    BattlenetAccount {
        products: Arc::new(products),
    }
}

#[async_trait]
impl StoreAccount for BattlenetAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Battlenet
    }

    fn store_name(&self) -> String {
        "Battle.net".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn reason(&self) -> Option<String> {
        None
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.battlenet", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let ok = win
            .run(AuthPage::<bool> {
                url: BATTLENET_LOGIN_URL.to_string(),
                allowed_sites: allowed_sites(&BATTLENET_SITES),
                on_navigate: Some(on_navigate_sync(|ctx| {
                    is_signed_in_url(&ctx.url).then_some(true)
                })),
                ..AuthPage::default()
            })
            .await?;
        if ok != Some(true) {
            return Ok(None);
        }
        let tokens = BattlenetTokens {
            kind: "cookie".to_string(),
            signed_in_at: now_iso(),
            account_id: None,
            extra: IndexMap::new(),
        };
        Ok(Some(to_account_tokens(&tokens)?))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        // The authorization redirect re-mints the 30-minute SESSIONID from the oauth.battle.net SSO cookies; landing
        // on the authorize page means those are gone too. No landing at all (offline, timeout) says nothing.
        let alive = ctx
            .hidden
            .run(AuthPage::<bool> {
                url: BATTLENET_LOGIN_URL.to_string(),
                allowed_sites: allowed_sites(&BATTLENET_SITES),
                on_navigate: Some(on_navigate_sync(|c| {
                    if is_dead_session_url(&c.url) {
                        Some(false)
                    } else if is_signed_in_url(&c.url) && c.loaded {
                        Some(true)
                    } else {
                        None
                    }
                })),
                ..AuthPage::default()
            })
            .await?;
        match alive {
            Some(false) => return Ok(None),
            None => {
                return Err(StoreUnavailableError::new(
                    "Battle.net",
                    Some(&t_main("mainAccounts.unavailable.accountPage", None)),
                )
                .into())
            }
            Some(true) => {}
        }
        let api = read_account_api(&*ctx.hidden).await?;
        let Some(api) = api.filter(|a| a.authenticated.as_ref().is_some_and(js_truthy)) else {
            return Ok(None);
        };
        // `{ ...tokens, accountId }`: everything the record held, with the account id of now (or none).
        let mut record = serde_json::to_value(tokens)?;
        if let Some(fields) = record.as_object_mut() {
            match api.account_id.as_ref().filter(|id| !id.is_null()) {
                Some(id) => {
                    fields.insert("accountId".to_string(), json!(js_string(id)));
                }
                None => {
                    fields.shift_remove("accountId");
                }
            }
        }
        Ok(Some(serde_json::from_value(record)?))
    }

    async fn display_name(
        &self,
        tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        let t: BattlenetTokens = from_account_tokens(tokens)?;
        Ok(t.account_id
            .filter(|id| !id.is_empty())
            .map(|id| format!("Account {id}")))
    }

    async fn fetch_owned(
        &self,
        _tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let games =
            load_json_via_window::<GamesAndSubs>(&*ctx.hidden, GAMES_URL, Some("Battle.net"))
                .await?;
        let Some(games) = games else {
            return Err(SessionExpiredError::new("Battle.net").into());
        };
        let classic =
            load_json_via_window::<ClassicGames>(&*ctx.hidden, CLASSIC_URL, Some("Battle.net"))
                .await?;
        let MapBattlenetOwnedResult { owned, unknown } =
            map_battlenet_owned(Some(&games), classic.as_ref(), &(self.products)());
        if !unknown.is_empty() {
            ctx.log.info(format!(
                "battlenet: {} unknown title(s) skipped: {}",
                unknown.len(),
                unknown.join(", ")
            ));
        }
        ctx.log
            .info(format!("battlenet: {} owned game(s)", owned.len()));
        Ok(owned)
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        let path = client.path.as_deref().filter(|p| !p.is_empty())?;
        if !client.installed {
            return None;
        }
        let products = (self.products)();
        let product = products.iter().find(|p| p.code == game.external_id);
        if product.is_some_and(|p| p.product_type == "classic") {
            return None;
        }
        let uid = game
            .extra
            .as_ref()
            .and_then(|extra| extra.get("uid"))
            .filter(|uid| !uid.is_null())
            .map(js_string)
            .or_else(|| product.map(|p| p.uid.clone()))
            .unwrap_or_default();
        let uid = js_trim(&uid);
        if !UID.is_match(uid) {
            return None;
        }
        Some(battlenet_install_spec(path, uid))
    }

    fn install_error(&self, game: &Game, client: &ClientInfo) -> Option<String> {
        if !client.installed {
            return Some(t_main("mainAccounts.install.battlenetMissing", None));
        }
        let products = (self.products)();
        let product = products.iter().find(|p| p.code == game.external_id);
        if product.is_some_and(|p| p.product_type == "classic") {
            return Some(t_main(
                "mainAccounts.install.battlenetClassic",
                Some(&translate_vars! { "title" => game.title.as_str() }),
            ));
        }
        Some(t_main("mainAccounts.install.battlenetUnknown", None))
    }
}
