//! Which sign-in art sources are set up: the services that can find a cover for any game by its name or hash
//! (SteamGridDB, ScreenScraper, IGDB, TheGamesDB). Without one of them a game the stores and the local caches
//! have no art for gets no cover; the library card says so (GameCard) and Settings › Metadata's "Refresh
//! missing" names them. The rules match each scraper's own `is_configured` (playout-core scrapers).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::types::{ArtKind, Game, MediaKind, ScrapersSettings, Settings};

/// The art sources that need the user's key or developer credentials, in Settings › Metadata order.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArtSignInSource {
    #[serde(rename = "steamgriddb")]
    Steamgriddb,
    #[serde(rename = "screenscraper")]
    Screenscraper,
    #[serde(rename = "igdb")]
    Igdb,
    #[serde(rename = "thegamesdb")]
    Thegamesdb,
}

impl ArtSignInSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArtSignInSource::Steamgriddb => "steamgriddb",
            ArtSignInSource::Screenscraper => "screenscraper",
            ArtSignInSource::Igdb => "igdb",
            ArtSignInSource::Thegamesdb => "thegamesdb",
        }
    }
}

impl fmt::Display for ArtSignInSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ArtSignInSource {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "steamgriddb" => Ok(ArtSignInSource::Steamgriddb),
            "screenscraper" => Ok(ArtSignInSource::Screenscraper),
            "igdb" => Ok(ArtSignInSource::Igdb),
            "thegamesdb" => Ok(ArtSignInSource::Thegamesdb),
            other => Err(anyhow::anyhow!("unknown ArtSignInSource: {other}")),
        }
    }
}

/// JS `String.prototype.trim` strips these and nothing else (WhiteSpace + LineTerminator).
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

fn filled(value: &str) -> bool {
    !value.trim_matches(is_js_whitespace).is_empty()
}

/// The sign-in art sources whose credentials are filled in.
pub fn configured_art_sources(scrapers: &ScrapersSettings) -> Vec<ArtSignInSource> {
    let mut out = Vec::new();
    if filled(&scrapers.steamgriddb.api_key) {
        out.push(ArtSignInSource::Steamgriddb);
    }
    if filled(&scrapers.screenscraper.dev_id) && filled(&scrapers.screenscraper.dev_password) {
        out.push(ArtSignInSource::Screenscraper);
    }
    if filled(&scrapers.igdb.client_id) && filled(&scrapers.igdb.client_secret) {
        out.push(ArtSignInSource::Igdb);
    }
    if filled(&scrapers.thegamesdb.api_key) {
        out.push(ArtSignInSource::Thegamesdb);
    }
    out
}

/// Whether any sign-in art source is set up (else a missing cover needs one: the card's notice).
pub fn art_sources_configured(settings: &Settings) -> bool {
    !configured_art_sources(&settings.scrapers).is_empty()
}

/// An art kind "Refresh missing" fills (screenshots are extras, not missing art).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MissingArtKind {
    #[serde(rename = "cover")]
    Cover,
    #[serde(rename = "hero")]
    Hero,
    #[serde(rename = "logo")]
    Logo,
    #[serde(rename = "icon")]
    Icon,
}

impl MissingArtKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MissingArtKind::Cover => "cover",
            MissingArtKind::Hero => "hero",
            MissingArtKind::Logo => "logo",
            MissingArtKind::Icon => "icon",
        }
    }

    /// The same kind as the art pipeline names it (every missing-art kind is an `ArtKind`).
    pub fn art_kind(&self) -> ArtKind {
        match self {
            MissingArtKind::Cover => ArtKind::Cover,
            MissingArtKind::Hero => ArtKind::Hero,
            MissingArtKind::Logo => ArtKind::Logo,
            MissingArtKind::Icon => ArtKind::Icon,
        }
    }
}

impl From<MissingArtKind> for ArtKind {
    fn from(kind: MissingArtKind) -> Self {
        kind.art_kind()
    }
}

impl fmt::Display for MissingArtKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MissingArtKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "cover" => Ok(MissingArtKind::Cover),
            "hero" => Ok(MissingArtKind::Hero),
            "logo" => Ok(MissingArtKind::Logo),
            "icon" => Ok(MissingArtKind::Icon),
            other => Err(anyhow::anyhow!("unknown MissingArtKind: {other}")),
        }
    }
}

/// The art kinds "Refresh missing" fills (screenshots are extras, not missing art).
pub const MISSING_ART_KINDS: [MissingArtKind; 4] = [
    MissingArtKind::Cover,
    MissingArtKind::Hero,
    MissingArtKind::Logo,
    MissingArtKind::Icon,
];

/// A non-empty path (JS truthiness of an optional string).
fn has_path(value: Option<&str>) -> bool {
    value.is_some_and(|path| !path.is_empty())
}

/// The art kinds the game has neither scraped art nor the user's own file for. A paired host's game (Streaming) has
/// its host's art: nothing is missing here.
pub fn missing_art_kinds(game: &Game) -> Vec<MissingArtKind> {
    if game.remote.is_some() {
        return Vec::new();
    }
    let custom = game.user.custom_media.as_ref();
    MISSING_ART_KINDS
        .into_iter()
        .filter(|kind| {
            let scraped = match kind {
                MissingArtKind::Cover => game.media.cover.as_deref(),
                MissingArtKind::Hero => game.media.hero.as_deref(),
                MissingArtKind::Logo => game.media.logo.as_deref(),
                MissingArtKind::Icon => game.media.icon.as_deref(),
            };
            let own = custom
                .and_then(|media| media.get(&MediaKind::from(kind.art_kind())))
                .map(String::as_str);
            !has_path(scraped) && !has_path(own)
        })
        .collect()
}
