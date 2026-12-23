// The game page's Steam links (Store, Workshop, PCGamingWiki, Guides: the SteamLinksGrid right of the feature grid)
// and the in-app web viewer that shows them inside PlayOut's window (main/web-viewer). Shared so the renderer, main
// and the mock API build the same addresses and the same viewer state.
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{Game, SourceId};

/// One of the game page's Steam links.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SteamLinkKind {
    #[serde(rename = "store")]
    Store,
    #[serde(rename = "workshop")]
    Workshop,
    #[serde(rename = "pcgamingwiki")]
    Pcgamingwiki,
    #[serde(rename = "guides")]
    Guides,
}

/// The four links, in grid order: top left, top right, bottom left, bottom right.
pub const STEAM_LINK_KINDS: [SteamLinkKind; 4] = [
    SteamLinkKind::Store,
    SteamLinkKind::Workshop,
    SteamLinkKind::Pcgamingwiki,
    SteamLinkKind::Guides,
];

impl SteamLinkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SteamLinkKind::Store => "store",
            SteamLinkKind::Workshop => "workshop",
            SteamLinkKind::Pcgamingwiki => "pcgamingwiki",
            SteamLinkKind::Guides => "guides",
        }
    }
}

impl std::fmt::Display for SteamLinkKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SteamLinkKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        STEAM_LINK_KINDS
            .iter()
            .copied()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("not a Steam link kind: {s}"))
    }
}

/// Whether the text names one of the four links (`SteamLinkKind::from_str` gives the kind itself).
pub fn is_steam_link_kind(value: &str) -> bool {
    STEAM_LINK_KINDS.iter().any(|kind| kind.as_str() == value)
}

/// A valid Steam app id (a positive whole number Steam could use).
pub fn is_steam_app_id(value: f64) -> bool {
    // NaN and the infinities fail `fract() == 0.0`, as they fail Number.isInteger.
    value.fract() == 0.0 && value > 0.0 && value < 2_147_483_648.0
}

/// `is_steam_app_id` for a number that is already whole.
fn is_steam_app_id_int(value: i64) -> bool {
    value > 0 && value < (1_i64 << 31)
}

/// The address of one link for a Steam app. PCGamingWiki: its own Steam-app-id redirect (github.com/PCGamingWiki/api,
/// `appid.php`), which sends the viewer to the game's wiki page.
///
/// PORT-NOTE: `app_id` is an `i64` (ids are integers in the port), so the fractions and NaN the TypeScript refused
/// here cannot be given at all; `is_steam_app_id` still refuses them.
pub fn steam_link_url(kind: SteamLinkKind, app_id: i64) -> anyhow::Result<String> {
    if !is_steam_app_id_int(app_id) {
        anyhow::bail!("not a Steam app id: {app_id}");
    }
    Ok(match kind {
        SteamLinkKind::Store => format!("https://store.steampowered.com/app/{app_id}/"),
        SteamLinkKind::Workshop => format!("https://steamcommunity.com/app/{app_id}/workshop/"),
        SteamLinkKind::Guides => format!("https://steamcommunity.com/app/{app_id}/guides/"),
        SteamLinkKind::Pcgamingwiki => {
            format!("https://www.pcgamingwiki.com/api/appid.php?appid={app_id}")
        }
    })
}

/// The fields of a game the Steam links read (TS: `Pick<Game, 'source' | 'externalId' | 'extra' | 'metadata'>`), so
/// a full `Game` and any lighter record of a game (the screens' game, a test's) are read the same way.
pub trait SteamLinksGame {
    /// `source === 'steam'`.
    fn is_steam_source(&self) -> bool;
    /// `externalId`.
    fn external_id(&self) -> &str;
    /// `extra.steamAppId` as stored (a number, or text from an older record); `None` when absent.
    fn extra_steam_app_id(&self) -> Option<Value>;
    /// `metadata.steamTags.workshop`; `None` when Steam's answer is not known yet.
    fn steam_workshop(&self) -> Option<bool>;
}

impl SteamLinksGame for Game {
    fn is_steam_source(&self) -> bool {
        self.source == SourceId::Steam
    }

    fn external_id(&self) -> &str {
        &self.external_id
    }

    fn extra_steam_app_id(&self) -> Option<Value> {
        // Through serde, so it does not matter how `extra`'s values are typed (string | number | boolean).
        let raw = self.extra.as_ref()?.get("steamAppId")?;
        serde_json::to_value(raw).ok()
    }

    fn steam_workshop(&self) -> Option<bool> {
        self.metadata.steam_tags.as_ref()?.workshop
    }
}

impl<T: SteamLinksGame + ?Sized> SteamLinksGame for &T {
    fn is_steam_source(&self) -> bool {
        (**self).is_steam_source()
    }

    fn external_id(&self) -> &str {
        (**self).external_id()
    }

    fn extra_steam_app_id(&self) -> Option<Value> {
        (**self).extra_steam_app_id()
    }

    fn steam_workshop(&self) -> Option<bool> {
        (**self).steam_workshop()
    }
}

/// The Steam app a game's links are for: Steam games only (a paired host's Steam game too, when its app id came with
/// it), by `extra.steamAppId` or the Steam provider's external id. `None` for every other game.
pub fn steam_links_app_id<G: SteamLinksGame + ?Sized>(game: &G) -> Option<i64> {
    if !game.is_steam_source() {
        return None;
    }
    // The first usable one: an empty or odd `extra.steamAppId` falls back to the external id.
    if let Some(n) = game.extra_steam_app_id().as_ref().and_then(app_id_of) {
        return Some(n);
    }
    app_id_of(&Value::String(game.external_id().to_string()))
}

/// What String.prototype.trim removes: Unicode White_Space without U+0085, plus the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

fn app_id_of(raw: &Value) -> Option<i64> {
    let n = match raw {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => {
            let digits = js_trim(text);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Digits only, so this reads like parseInt (a run too long for an integer becomes a large float,
            // which is no app id).
            digits.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if is_steam_app_id(n) {
        Some(n as i64)
    } else {
        None
    }
}

/// Whether the Workshop square shows: only when Steam said the app has a Workshop (its store category 30, read with
/// the Steam tags into `metadata.steamTags.workshop`, or asked for when the game's page opens: api.steamWorkshopCheck).
/// Not known yet (absent) or none: hidden, since most Steam games have no Workshop.
pub fn steam_workshop_shown<G: SteamLinksGame + ?Sized>(game: &G) -> bool {
    game.steam_workshop() == Some(true)
}

/// Whether the game's page asks Steam about its Workshop when it opens (api.steamWorkshopCheck): a Steam game with an
/// app id whose Workshop answer is not known yet. Main asks once per game per run, and not while the Steam tags are off.
pub fn steam_workshop_unknown<G: SteamLinksGame + ?Sized>(game: &G) -> bool {
    steam_links_app_id(game).is_some() && game.steam_workshop().is_none()
}

/// A link the viewer holds back (`WebViewerState::held`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebViewerHeld {
    pub url: String,
    pub host: String,
}

/// What the viewer shows, sent with every change (event 'web-viewer:state').
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebViewerState {
    pub open: bool,
    /// The link it was opened for (its square stays marked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SteamLinkKind>,
    /// The page shown now, its title and host (the top bar).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
    /// The page failed to load (no network): the bar says so; Reload tries again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    /// A link to another site the page asked for without the user clicking (a script's pop-up or redirect, a
    /// download): not opened by itself; the bar offers it ('open-link' opens it in the default browser,
    /// 'dismiss-link' drops it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<WebViewerHeld>,
}

pub const CLOSED_WEB_VIEWER: WebViewerState = WebViewerState {
    open: false,
    kind: None,
    url: None,
    title: None,
    host: None,
    can_go_back: false,
    can_go_forward: false,
    loading: false,
    failed: None,
    held: None,
};

impl Default for WebViewerState {
    fn default() -> Self {
        CLOSED_WEB_VIEWER
    }
}

/// One of the viewer's buttons (webViewerAction).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebViewerAction {
    #[serde(rename = "back")]
    Back,
    #[serde(rename = "forward")]
    Forward,
    #[serde(rename = "reload")]
    Reload,
    #[serde(rename = "external")]
    External,
    #[serde(rename = "open-link")]
    OpenLink,
    #[serde(rename = "dismiss-link")]
    DismissLink,
}

/// The viewer's buttons (webViewerAction).
pub const WEB_VIEWER_ACTIONS: [WebViewerAction; 6] = [
    WebViewerAction::Back,
    WebViewerAction::Forward,
    WebViewerAction::Reload,
    WebViewerAction::External,
    WebViewerAction::OpenLink,
    WebViewerAction::DismissLink,
];

impl WebViewerAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            WebViewerAction::Back => "back",
            WebViewerAction::Forward => "forward",
            WebViewerAction::Reload => "reload",
            WebViewerAction::External => "external",
            WebViewerAction::OpenLink => "open-link",
            WebViewerAction::DismissLink => "dismiss-link",
        }
    }
}

impl std::fmt::Display for WebViewerAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WebViewerAction {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        WEB_VIEWER_ACTIONS
            .iter()
            .copied()
            .find(|action| action.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("not a web viewer action: {s}"))
    }
}

/// Where the page sits in PlayOut's window, in the renderer's CSS pixels (setWebViewerBounds).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebViewerBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
