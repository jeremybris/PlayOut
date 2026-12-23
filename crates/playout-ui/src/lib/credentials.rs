//! The metadata services' credential fields in Settings › Metadata. The port of lib/credentials.ts.

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::types::{
    CredentialService, IgdbCredentials, ScreenscraperCredentials, ServiceCredentials,
};
use serde_json::{json, Value};

use crate::i18n::t;

/// The name each service is shown under: `CREDENTIAL_SERVICE_NAMES[&service]` (every service has one).
pub static CREDENTIAL_SERVICE_NAMES: LazyLock<IndexMap<CredentialService, &'static str>> =
    LazyLock::new(|| {
        IndexMap::from([
            (CredentialService::Steamgriddb, "SteamGridDB"),
            (CredentialService::Igdb, "IGDB"),
            (CredentialService::Screenscraper, "ScreenScraper"),
            (CredentialService::Thegamesdb, "TheGamesDB"),
            (CredentialService::Steam, "Steam"),
            (CredentialService::Retroachievements, "RetroAchievements"),
        ])
    });

/// Whether a service's fields are filled in enough to ask the service about them. Half-entered pairs (a client ID
/// without its secret, a user name without its password, a SteamID64 still being typed) wait, so a pause while
/// typing does not report an error the user is about to fix.
pub fn credentials_ready(service: CredentialService, credentials: &ServiceCredentials) -> bool {
    // The fields say which service they are of; the original could not check that.
    if service != credentials.service() {
        return false;
    }
    match credentials {
        ServiceCredentials::Steamgriddb(c) => filled(&c.api_key),
        ServiceCredentials::Thegamesdb(c) => filled(&c.api_key),
        ServiceCredentials::Igdb(c) => filled(&c.client_id) && filled(&c.client_secret),
        ServiceCredentials::Screenscraper(c) => {
            let dev = filled(&c.dev_id) && filled(&c.dev_password);
            let dev_started = filled(&c.dev_id) || filled(&c.dev_password);
            let user_pair = filled(&c.user) && !c.password.is_empty();
            let user_started = filled(&c.user) || !c.password.is_empty();
            // A complete user login without developer credentials is tested too: the answer says what is missing.
            if dev {
                user_pair || !user_started
            } else {
                user_pair && !dev_started
            }
        }
        ServiceCredentials::Steam(c) => {
            let id = js_trim(&c.steam_id64);
            // Digits only and fewer than 17: still being typed. Anything else is either complete or clearly wrong.
            let typing = (1..=16).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
            filled(&c.api_key) && !typing
        }
        ServiceCredentials::Retroachievements(c) => filled(&c.username) && filled(&c.api_key),
    }
}

/// Identity of a tested value set, so the same values are not sent to a service twice in a row.
pub fn credentials_signature(credentials: &ServiceCredentials) -> String {
    let mut fields: Vec<(String, Value)> = match serde_json::to_value(credentials) {
        Ok(Value::Object(fields)) => fields.into_iter().collect(),
        _ => Vec::new(),
    };
    fields.sort_by(|(a, _), (b, _)| a.cmp(b));
    let fields: Vec<Value> = fields
        .into_iter()
        .map(|(key, value)| match value.as_str() {
            Some(text) if key != "password" => json!([key, js_trim(text)]),
            _ => json!([key, value]),
        })
        .collect();
    Value::Array(fields).to_string()
}

/// JS `value.trim()`.
fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}')
}

fn filled(value: &str) -> bool {
    !js_trim(value).is_empty()
}

/// What IGDB still needs when only one of its two fields is filled in: the client ID alone is not enough (Twitch
/// issues a token only for the pair), and a half-entered pair is never checked, so it would otherwise fail silently.
pub fn igdb_missing_half(credentials: &IgdbCredentials) -> Option<String> {
    let id = filled(&credentials.client_id);
    let secret = filled(&credentials.client_secret);
    match (id, secret) {
        (true, false) => Some(t("lib.credentials.igdbNeedsSecret")),
        (false, true) => Some(t("lib.credentials.igdbNeedsId")),
        _ => None,
    }
}

/// ScreenScraper with the user name and password filled in but not the developer ID and password: the user account
/// alone does not let PlayOut ask ScreenScraper (no covers), so Settings › Metadata says so under its fields.
pub fn screen_scraper_needs_dev(credentials: &ScreenscraperCredentials) -> Option<String> {
    let user = filled(&credentials.user) && filled(&credentials.password);
    let dev = filled(&credentials.dev_id) && filled(&credentials.dev_password);
    (user && !dev).then(|| t("lib.credentials.screenscraperNeedsDev"))
}
