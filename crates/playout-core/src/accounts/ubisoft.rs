// Ubisoft Connect: no account import in this release (the only owned-games endpoint rejects the public app id,
// docs/research/store-accounts.md §7). Installed games still come from the client, and an uninstalled record that
// another path created can be handed to `uplay://install/<id>`.
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use playout_shared::types::{ClientInfo, Game, OwnedGame, StoreSourceId};
use serde_json::Value;

use super::types::{AccountContext, AccountTokens, AuthWindow, InstallSpec, StoreAccount};
use crate::i18n::t_main;

pub fn ubisoft_reason() -> String {
    t_main("mainAccounts.ubisoft.noSignIn", None)
}

/// `String(value)` of a provider id (`Game.extra` holds strings, numbers and booleans).
pub(crate) fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(integer) = number.as_u64() {
                integer.to_string()
            } else {
                match number.as_f64() {
                    Some(float) if float.fract() == 0.0 && float.abs() < 1e21 => {
                        format!("{float:.0}")
                    }
                    Some(float) => float.to_string(),
                    None => number.to_string(),
                }
            }
        }
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// `String(game.extra?.[key] ?? game.externalId)`: the provider's id of the game, else its external id.
pub(crate) fn extra_or_external_id(game: &Game, key: &str) -> String {
    match game.extra.as_ref().and_then(|extra| extra.get(key)) {
        Some(value) if !value.is_null() => js_string(value),
        _ => game.external_id.clone(),
    }
}

/// `/^\d+$/`.
pub(crate) fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The Ubisoft Connect store module.
#[derive(Debug, Clone, Copy, Default)]
pub struct UbisoftAccount;

#[async_trait]
impl StoreAccount for UbisoftAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Ubisoft
    }

    fn store_name(&self) -> String {
        "Ubisoft Connect".to_string()
    }

    fn supported(&self) -> bool {
        false
    }

    fn reason(&self) -> Option<String> {
        Some(ubisoft_reason())
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.ubisoft", None)
    }

    async fn sign_in(
        &self,
        _win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        Ok(None)
    }

    async fn refresh(
        &self,
        _tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        Ok(None)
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
        _tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        Ok(Vec::new())
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        if !client.installed {
            return None;
        }
        let id = extra_or_external_id(game, "ubisoftId");
        let id = id.trim();
        if is_digits(id) {
            Some(InstallSpec::Uri {
                uri: format!("uplay://install/{id}"),
            })
        } else {
            None
        }
    }

    fn install_error(&self, _game: &Game, client: &ClientInfo) -> Option<String> {
        Some(if client.installed {
            t_main("mainAccounts.install.ubisoftNoId", None)
        } else {
            t_main("mainAccounts.install.ubisoftMissing", None)
        })
    }
}

pub fn create_ubisoft_account() -> UbisoftAccount {
    UbisoftAccount
}

/// TS `export const ubisoftAccount = createUbisoftAccount()`.
pub static UBISOFT_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_ubisoft_account()));

/// `ubisoftAccount`: the shared instance.
pub fn ubisoft_account() -> Arc<dyn StoreAccount> {
    UBISOFT_ACCOUNT.clone()
}
