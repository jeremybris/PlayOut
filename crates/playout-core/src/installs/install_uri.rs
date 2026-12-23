//! Install URIs per store (docs/research/store-accounts.md §8 "Install URIs"). The URI is the `launch` of an owned,
//! not installed game (ARCHITECTURE.md §3) and what `shell.openExternal` receives, so every scheme is allow-listed
//! and the protocol-specific parts (app ids, product ids) are encoded before they enter the string.

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::types::{Game, LaunchSpec, OwnedGame, StoreSourceId};
use serde_json::Value;

/// The only schemes `install_game` hands to the shell; anything else is refused before `shell.openExternal`.
pub const ALLOWED_INSTALL_SCHEMES: [&str; 8] = [
    "steam:",
    "com.epicgames.launcher:",
    "goggalaxy:",
    "origin2:",
    "battlenet:",
    "uplay:",
    "msxbox:",
    "ms-windows-store:",
];

/// The scheme of a URI with its colon, lower case (`/^([a-z][a-z0-9.+-]*:)/i`); `None` when it has none.
fn scheme_of(uri: &str) -> Option<String> {
    let bytes = uri.as_bytes();
    if !bytes.first()?.is_ascii_alphabetic() {
        return None;
    }
    let rest = bytes[1..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
        .count();
    let end = 1 + rest;
    if bytes.get(end) != Some(&b':') {
        return None;
    }
    Some(uri[..=end].to_ascii_lowercase())
}

pub fn is_allowed_install_uri(uri: &str) -> bool {
    match scheme_of(uri) {
        Some(scheme) => ALLOWED_INSTALL_SCHEMES.contains(&scheme.as_str()),
        None => false,
    }
}

/// The ids a URI is built from (TS `Pick<OwnedGame, 'externalId' | 'extra'>`): an owned game as a store account
/// lists it, or a library record.
pub trait IdSource {
    fn external_id(&self) -> &str;
    fn extra(&self) -> Option<&IndexMap<String, Value>>;
}

impl IdSource for OwnedGame {
    fn external_id(&self) -> &str {
        &self.external_id
    }

    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra.as_ref()
    }
}

impl IdSource for Game {
    fn external_id(&self) -> &str {
        &self.external_id
    }

    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra.as_ref()
    }
}

impl<T: IdSource + ?Sized> IdSource for &T {
    fn external_id(&self) -> &str {
        (**self).external_id()
    }

    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        (**self).extra()
    }
}

/// JavaScript's `String(number)` for a JSON number.
fn js_number_string(number: &serde_json::Number) -> String {
    if !number.is_f64() {
        return number.to_string();
    }
    match number.as_f64() {
        Some(float) if float.is_nan() => "NaN".to_string(),
        Some(float) if float.is_infinite() => {
            if float > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
        }
        Some(float) if float.fract() == 0.0 && float.abs() < 1e21 => format!("{}", float as i128),
        Some(float) => float.to_string(),
        None => number.to_string(),
    }
}

/// JavaScript's `String(value)` for the JSON values an `extra` map holds.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => js_number_string(number),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// The characters JavaScript's `String.prototype.trim` removes.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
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

/// One of the provider's own ids as trimmed text: `None` when absent, null or blank.
pub(crate) fn extra_string(extra: Option<&IndexMap<String, Value>>, key: &str) -> Option<String> {
    let value = extra?.get(key)?;
    if value.is_null() {
        return None;
    }
    let text = js_string(value);
    let text = text.trim_matches(is_js_whitespace);
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// `/^\d+$/`.
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `/^[A-Za-z0-9]+$/`.
fn is_alphanumeric(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// JavaScript's `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `extraString(game, key) ?? game.externalId`.
fn id_or_external(game: &(impl IdSource + ?Sized), key: &str) -> String {
    extra_string(game.extra(), key).unwrap_or_else(|| game.external_id().to_string())
}

/// The protocol URI that opens the store client's install dialog for a game, or `None` when the store has no URI
/// form (Battle.net installs through the client exe, see `InstallService`) or the ids it needs are missing.
pub fn install_uri_for(source: StoreSourceId, game: &(impl IdSource + ?Sized)) -> Option<String> {
    match source {
        StoreSourceId::Steam => {
            let app_id = id_or_external(game, "steamAppId");
            is_digits(&app_id).then(|| format!("steam://install/{app_id}"))
        }
        StoreSourceId::Epic => {
            let app_name = id_or_external(game, "epicAppName");
            (!app_name.is_empty()).then(|| {
                format!(
                    "com.epicgames.launcher://apps/{}?action=install",
                    encode_uri_component(&app_name)
                )
            })
        }
        StoreSourceId::Gog => {
            let id = id_or_external(game, "gogProductId");
            is_digits(&id).then(|| format!("goggalaxy://openGameView/{id}"))
        }
        StoreSourceId::Xbox => {
            let store_id = extra_string(game.extra(), "storeId")?;
            is_alphanumeric(&store_id).then(|| {
                format!(
                    "msxbox://game/?productId={}",
                    encode_uri_component(&store_id)
                )
            })
        }
        StoreSourceId::Ea => {
            let content_id = id_or_external(game, "contentId");
            (!content_id.is_empty() && !content_id.starts_with("path:")).then(|| {
                format!(
                    "origin2://game/launch/?offerIds={}",
                    encode_uri_component(&content_id)
                )
            })
        }
        StoreSourceId::Ubisoft => {
            let id = id_or_external(game, "ubisoftId");
            is_digits(&id).then(|| format!("uplay://install/{id}"))
        }
        StoreSourceId::Battlenet => None,
    }
}

/// Xbox's fallback when the Xbox app is missing: the Microsoft Store product page.
pub fn ms_store_uri_for(game: &(impl IdSource + ?Sized)) -> Option<String> {
    let store_id = extra_string(game.extra(), "storeId")?;
    is_alphanumeric(&store_id).then(|| {
        format!(
            "ms-windows-store://pdp/?ProductId={}",
            encode_uri_component(&store_id)
        )
    })
}

/// The `launch` of an owned-only record (`merge_owned`): the install URI, or for Battle.net a `battlenet://` URI the
/// install tracker rewrites into the client command (the launcher never runs it: `launch_game` refuses uninstalled
/// games). An unknown form falls back to the store's own library page so the record is never without a launch.
pub fn install_launch_spec(source: StoreSourceId, game: &(impl IdSource + ?Sized)) -> LaunchSpec {
    if let Some(uri) = install_uri_for(source, game) {
        return LaunchSpec::Uri { uri };
    }
    if source == StoreSourceId::Battlenet {
        return LaunchSpec::Uri {
            uri: format!("battlenet://{}", game.external_id()),
        };
    }
    if source == StoreSourceId::Xbox {
        if let Some(store) = ms_store_uri_for(game) {
            return LaunchSpec::Uri { uri: store };
        }
    }
    LaunchSpec::Uri {
        uri: library_page(source).to_string(),
    }
}

/// Each store client's own library view (the fallback `launch` of an owned record without usable ids).
pub static LIBRARY_PAGE: LazyLock<IndexMap<StoreSourceId, &'static str>> = LazyLock::new(|| {
    StoreSourceId::ALL
        .iter()
        .map(|source| (*source, library_page(*source)))
        .collect()
});

/// One entry of [`LIBRARY_PAGE`] (total: every store has one).
pub fn library_page(source: StoreSourceId) -> &'static str {
    match source {
        StoreSourceId::Steam => "steam://open/games",
        StoreSourceId::Epic => "com.epicgames.launcher://store/library",
        StoreSourceId::Gog => "goggalaxy://openGameView",
        StoreSourceId::Ea => "origin2://library/open",
        StoreSourceId::Battlenet => "battlenet://",
        StoreSourceId::Ubisoft => "uplay://open",
        StoreSourceId::Xbox => "msxbox://",
    }
}

/// Where each store client lists its downloads (paused there, since PlayOut cannot pause a store's download).
pub fn store_downloads_page(source: StoreSourceId) -> String {
    if source == StoreSourceId::Steam {
        "steam://open/downloads".to_string()
    } else {
        library_page(source).to_string()
    }
}

/// The shape of [`ALLOWED_UNINSTALL_URIS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowedUninstallUris {
    pub schemes: &'static [&'static str],
    /// Exact URIs allowed outside the schemes (Windows Settings has many pages; only Apps & features).
    pub exact: &'static [&'static str],
}

/// "Delete from this PC" of a store game: the store client's own uninstall flow (it asks for confirmation itself).
/// The schemes are a separate allow-list: the install ones plus the one Windows Settings page Xbox games uninstall
/// from.
pub const ALLOWED_UNINSTALL_URIS: AllowedUninstallUris = AllowedUninstallUris {
    schemes: &[
        "steam:",
        "com.epicgames.launcher:",
        "uplay:",
        "origin2:",
        "battlenet:",
        "goggalaxy:",
    ],
    exact: &["ms-settings:appsfeatures"],
};

pub fn is_allowed_uninstall_uri(uri: &str) -> bool {
    if ALLOWED_UNINSTALL_URIS
        .exact
        .contains(&uri.to_lowercase().as_str())
    {
        return true;
    }
    match scheme_of(uri) {
        Some(scheme) => ALLOWED_UNINSTALL_URIS.schemes.contains(&scheme.as_str()),
        None => false,
    }
}

/// The protocol URI that starts the store client's uninstall of a game, or `None` when the store has none (GOG runs
/// GalaxyClient.exe, EA and Battle.net the game's Add/Remove Programs entry: see `gog_uninstall_args`) or ids are
/// missing.
pub fn uninstall_uri_for(source: StoreSourceId, game: &(impl IdSource + ?Sized)) -> Option<String> {
    match source {
        StoreSourceId::Steam => {
            let app_id = id_or_external(game, "steamAppId");
            is_digits(&app_id).then(|| format!("steam://uninstall/{app_id}"))
        }
        StoreSourceId::Epic => {
            let app_name = id_or_external(game, "epicAppName");
            (!app_name.is_empty()).then(|| {
                format!(
                    "com.epicgames.launcher://apps/{}?action=uninstall",
                    encode_uri_component(&app_name)
                )
            })
        }
        StoreSourceId::Ubisoft => {
            let id = id_or_external(game, "ubisoftId");
            is_digits(&id).then(|| format!("uplay://uninstall/{id}"))
        }
        // Store apps uninstall from Settings > Apps (no per-app URI).
        StoreSourceId::Xbox => Some("ms-settings:appsfeatures".to_string()),
        StoreSourceId::Gog | StoreSourceId::Ea | StoreSourceId::Battlenet => None,
    }
}

/// GalaxyClient.exe's uninstall command line (same form as its installGame), or `None` without a numeric product id.
pub fn gog_uninstall_args(game: &(impl IdSource + ?Sized)) -> Option<Vec<String>> {
    let id = id_or_external(game, "gogProductId");
    is_digits(&id).then(|| vec!["/command=uninstall".to_string(), format!("/gameId={id}")])
}
