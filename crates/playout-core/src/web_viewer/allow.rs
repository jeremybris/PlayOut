// What the in-app web viewer (viewer.rs) may show. Pure, so the decisions are tested without a window system.
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::Url;

/// The sites the viewer shows itself: the Steam store and community (Store, Workshop, Guides) and PCGamingWiki (its
/// Steam-app-id redirect lands on www). Exact host names only: a look-alike (steamcommunity.com.evil.com,
/// evil-steamcommunity.com) is not one of them. Images, scripts and video the pages load from Steam's CDNs
/// (*.steamstatic.com, Akamai) are sub-resources, not navigations, and load as in any browser.
pub const WEB_VIEWER_HOSTS: [&str; 4] = [
    "store.steampowered.com",
    "steamcommunity.com",
    "pcgamingwiki.com",
    "www.pcgamingwiki.com",
];

/// What to do with an address the viewer's page navigates to or opens in a new window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebViewerDecision {
    /// https on one of [`WEB_VIEWER_HOSTS`] (default port, no user name or password in it): shown in the viewer.
    #[serde(rename = "allow")]
    Allow,
    /// Any other http(s) address: opened in the user's default browser instead.
    #[serde(rename = "external")]
    External,
    /// Everything else (data:, javascript:, file:, steam:, blob:, unparseable): never opened.
    #[serde(rename = "block")]
    Block,
}

impl WebViewerDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            WebViewerDecision::Allow => "allow",
            WebViewerDecision::External => "external",
            WebViewerDecision::Block => "block",
        }
    }
}

impl FromStr for WebViewerDecision {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "allow" => Ok(WebViewerDecision::Allow),
            "external" => Ok(WebViewerDecision::External),
            "block" => Ok(WebViewerDecision::Block),
            _ => Err(anyhow::anyhow!("not a web viewer decision: {s}")),
        }
    }
}

fn decide(parsed: &Url) -> WebViewerDecision {
    // The parser gives the scheme and the host in lower case, and no port when it is the scheme's default one.
    let https = parsed.scheme() == "https";
    if !https && parsed.scheme() != "http" {
        return WebViewerDecision::Block;
    }
    if https
        && parsed.username().is_empty()
        && parsed.password().unwrap_or("").is_empty()
        && parsed.port().is_none()
        && parsed
            .host_str()
            .is_some_and(|host| WEB_VIEWER_HOSTS.contains(&host.to_lowercase().as_str()))
    {
        return WebViewerDecision::Allow;
    }
    WebViewerDecision::External
}

pub fn web_viewer_decision(url: &str) -> WebViewerDecision {
    match Url::parse(url) {
        Ok(parsed) => decide(&parsed),
        Err(_) => WebViewerDecision::Block,
    }
}

/// The longest address handed to the default browser (a page could make one up of any length).
pub const EXTERNAL_URL_MAX: usize = 4096;

/// The address to give the default browser for one the page asked for: the canonical form the URL parser made of it
/// (the string that was checked, not the page's own spelling), http(s) only and of a sane length; `None`: none.
pub fn external_href(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if decide(&parsed) == WebViewerDecision::Block {
        return None;
    }
    // A canonical http(s) address is ASCII, so its bytes are the characters JavaScript counted.
    let href = String::from(parsed);
    (href.len() <= EXTERNAL_URL_MAX).then_some(href)
}

/// The host shown in the viewer's top bar (`""` for an address that does not parse).
pub fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
        .unwrap_or_default()
}

/// A scroll step from the renderer: a finite number of pixels, at most a few screens either way.
///
/// PORT-NOTE: the TypeScript took any value and answered 0 for one that is no number; here the type says it is one.
pub fn clamp_scroll(delta_y: f64) -> i64 {
    if !delta_y.is_finite() {
        return 0;
    }
    // Math.round: halves go up. (Not `floor(x + 0.5)`: that sum rounds 0.49999999999999994 up to 1.)
    let floor = delta_y.floor();
    let rounded = if delta_y - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    rounded.clamp(-5000.0, 5000.0) as i64
}
