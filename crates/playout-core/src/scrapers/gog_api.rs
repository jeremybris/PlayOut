use std::sync::{Arc, LazyLock};

use anyhow::bail;
use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use playout_shared::types::{
    ArtKind, Game, GameMetadata, GameMetadataLinks, MetadataCandidate, ScraperId, Settings,
    SourceId,
};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::http::{http_json, HttpError, HttpOptions, RateLimiter, RequestInit};
use super::steam_store::{describe_error, html_to_text};
use super::types::{ScrapedMedia, ScrapedResult, Scraper};
use crate::logger::{create_logger, Logger};
use crate::util::text::js_trim;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("scrapers:gog"));

const PRODUCTS_API: &str = "https://api.gog.com/products";
const V2_API: &str = "https://api.gog.com/v2/games";
const GAMESDB_API: &str = "https://gamesdb.gog.com/platforms/gog/external_releases";
const CATALOG_API: &str = "https://catalog.gog.com/v1/catalog";
const STORE_BASE: &str = "https://www.gog.com/game";
const TTL_MS: i64 = 24 * 60 * 60 * 1000;
const CACHE_MAX: usize = 500;
const MAX_SCREENSHOTS: usize = 8;
const MAX_SEARCH_RESULTS: usize = 8;

// Internal store endpoints without published limits: stay well below one request per second per game.
static LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(2.0, Some(2.0)));

/// Waits for the limiter. In tests it never waits: rate limiting is covered by the http tests, here it would only
/// slow the suite down (the original tests mock the class the same way).
async fn take() {
    #[cfg(not(test))]
    LIMITER.take().await;
    #[cfg(test)]
    let _ = &LIMITER;
}

// ---------------------------------------------------------------------------
// Response shapes (only the fields we read)
// ---------------------------------------------------------------------------

/// A field that is absent, null or of another shape than expected reads as None (the original cast the parsed JSON
/// without checking it; a field it could not use was as good as absent).
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// A list as [`lenient`] reads it, less the entries that cannot be used: a null among the developers leaves that one
/// out, not all of them (`item?.name`).
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let Value::Array(items) = Value::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(Some(
        items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
    ))
}

/// Texts by locale, less the locales without one: a null 'en-US' falls back to the others (`??`), and a null in a
/// locale that is not read does not cost the text of the one that is.
/// PORT-NOTE: of a record with neither 'en-US' nor '*', the first locale that has a text is taken (JS: the first
/// locale, and no text at all when that one was null).
fn lenient_map<'de, D>(deserializer: D) -> Result<Option<IndexMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Value::Object(texts) = Value::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(Some(
        texts
            .into_iter()
            .filter_map(|(locale, text)| match text {
                Value::String(text) => Some((locale, text)),
                _ => None,
            })
            .collect(),
    ))
}

/// `product.id`: a number (GOG sends one), or the digits of one as text.
fn product_id<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let id = match &value {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
                .map(|f| f as i64)
        }),
        Value::String(s) => js_trim(s).parse::<i64>().ok(),
        _ => None,
    };
    id.ok_or_else(|| serde::de::Error::custom("the GOG product has no usable id"))
}

/// `GogProduct.images`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProductImages {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo2x: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    #[serde(
        default,
        rename = "sidebarIcon",
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub sidebar_icon: Option<String>,
}

/// `GogProduct.links`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProductLinks {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub product_card: Option<String>,
}

/// `GogProduct.description`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProductDescription {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub lead: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub full: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub whats_cool_about_it: Option<String>,
}

/// `GogProduct.screenshots[].formatted_images[]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProductFormattedImage {
    pub formatter_name: String,
    pub image_url: String,
}

/// `GogProduct.screenshots[]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProductScreenshot {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub image_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub formatter_template_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub formatted_images: Option<Vec<GogProductFormattedImage>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogProduct {
    #[serde(deserialize_with = "product_id")]
    pub id: i64,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub slug: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_date: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<GogProductImages>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub links: Option<GogProductLinks>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<GogProductDescription>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub screenshots: Option<Vec<GogProductScreenshot>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GamesDbImage {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub url_format: Option<String>,
}

/// An item of `developers` / `publishers`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GamesDbNamed {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
}

/// An item of `genres`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GamesDbGenre {
    #[serde(
        default,
        deserialize_with = "lenient_map",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<IndexMap<String, String>>,
}

/// `GamesDbRelease.game`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GamesDbGame {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_release_date: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub developers: Option<Vec<GamesDbNamed>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub publishers: Option<Vec<GamesDbNamed>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub genres: Option<Vec<GamesDbGenre>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub aggregated_rating: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient_map",
        skip_serializing_if = "Option::is_none"
    )]
    pub summary: Option<IndexMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub vertical_cover: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub cover: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub horizontal_artwork: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub square_icon: Option<GamesDbImage>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub screenshots: Option<Vec<GamesDbImage>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GamesDbRelease {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_release_date: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_map",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<IndexMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "lenient_map",
        skip_serializing_if = "Option::is_none"
    )]
    pub summary: Option<IndexMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub game: Option<GamesDbGame>,
}

/// An item of `GogV2Game._links`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogV2Link {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub href: Option<String>,
}

/// `GogV2Game._links`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogV2Links {
    #[serde(
        default,
        rename = "boxArtImage",
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub box_art_image: Option<GogV2Link>,
    #[serde(
        default,
        rename = "backgroundImage",
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub background_image: Option<GogV2Link>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo: Option<GogV2Link>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<GogV2Link>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GogV2Game {
    #[serde(
        default,
        rename = "_links",
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub links: Option<GogV2Links>,
}

/// The file type of a gamesdb image (`ext` of [`games_db_image_url`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GamesDbImageExt {
    #[serde(rename = "jpg")]
    Jpg,
    #[serde(rename = "png")]
    Png,
    #[serde(rename = "webp")]
    Webp,
}

impl GamesDbImageExt {
    pub fn as_str(&self) -> &'static str {
        match self {
            GamesDbImageExt::Jpg => "jpg",
            GamesDbImageExt::Png => "png",
            GamesDbImageExt::Webp => "webp",
        }
    }
}

impl std::str::FromStr for GamesDbImageExt {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "jpg" => Ok(GamesDbImageExt::Jpg),
            "png" => Ok(GamesDbImageExt::Png),
            "webp" => Ok(GamesDbImageExt::Webp),
            other => Err(anyhow::anyhow!("unknown GamesDbImageExt: {other}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static DIGITS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+$").expect("a valid pattern"));
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^https?://").expect("a valid pattern"));
static DATE_PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]{4})[-.]([0-9]{2})[-.]([0-9]{2})").expect("a valid pattern")
});

/// `String(n)` of a JSON number: whole numbers without a fraction, as JavaScript writes them.
fn js_number_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    match n.as_f64() {
        Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => (f as i64).to_string(),
        Some(f) => f.to_string(),
        None => "NaN".to_string(),
    }
}

/// The GOG product id of a game: `extra.gogProductId`, or the external id of a game from the GOG provider.
pub fn gog_product_id_of(game: &Game) -> Option<String> {
    // `extra?.gogProductId ?? (...)`: null counts as absent.
    let from_extra = game
        .extra
        .as_ref()
        .and_then(|extra| extra.get("gogProductId"))
        .filter(|value| !value.is_null());
    let id = match from_extra {
        Some(Value::Number(n)) => js_number_text(n),
        Some(Value::String(s)) => js_trim(s).to_string(),
        Some(_) => String::new(),
        None if game.source == SourceId::Gog => js_trim(&game.external_id).to_string(),
        None => String::new(),
    };
    DIGITS.is_match(&id).then_some(id)
}

/// GOG image links come protocol-relative ("//images-2.gog-statics.com/...").
fn absolute_url(url: Option<&str>) -> Option<String> {
    let url = url.filter(|u| !u.is_empty())?;
    if url.starts_with("//") {
        return Some(format!("https:{url}"));
    }
    HTTP_URL.is_match(url).then(|| url.to_string())
}

/// Fill a gamesdb `url_format` template (`...{formatter}.{ext}?namespace=gamesdb`).
pub fn games_db_image_url(
    image: Option<&GamesDbImage>,
    formatter: &str,
    ext: GamesDbImageExt,
) -> Option<String> {
    let template = image?.url_format.as_deref().filter(|t| !t.is_empty())?;
    if !template.contains("{formatter}") {
        return None;
    }
    // String.prototype.replace with a text pattern: the first occurrence only.
    Some(
        template
            .replacen("{formatter}", formatter, 1)
            .replacen("{ext}", ext.as_str(), 1),
    )
}

/// 'YYYY-MM-DD' from an ISO timestamp or a 'YYYY.MM.DD' catalog date, taken as written (no time-zone shift).
pub fn gog_date_part(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let m = DATE_PART.captures(js_trim(value))?;
    Some(format!("{}-{}-{}", &m[1], &m[2], &m[3]))
}

fn localized(value: Option<&IndexMap<String, String>>) -> Option<String> {
    let value = value?;
    let text = value
        .get("en-US")
        .or_else(|| value.get("*"))
        .or_else(|| value.values().next())?;
    let trimmed = js_trim(text);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn names(list: Option<&[GamesDbNamed]>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list.unwrap_or(&[]) {
        let n = item.name.as_deref().map(js_trim).unwrap_or("");
        if !n.is_empty() && !out.iter().any(|known| known == n) {
            out.push(n.to_string());
        }
    }
    out
}

fn product_screenshots(product: &GogProduct) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for shot in product.screenshots.as_deref().unwrap_or(&[]) {
        let large = shot
            .formatted_images
            .as_deref()
            .and_then(|images| images.iter().find(|f| f.formatter_name == "ggvgl_2x"))
            .map(|f| f.image_url.clone());
        let url = large.or_else(|| {
            shot.formatter_template_url
                .as_deref()
                .map(|template| template.replacen("{formatter}", "ggvgl_2x", 1))
        });
        if let Some(url) = url.filter(|u| !u.is_empty()) {
            out.push(url);
        }
        if out.len() >= MAX_SCREENSHOTS {
            break;
        }
    }
    out
}

/// `product.title?.trim() || fallback`.
fn product_title(product: &GogProduct) -> Option<String> {
    let title = product.title.as_deref().map(js_trim).unwrap_or("");
    (!title.is_empty()).then(|| title.to_string())
}

/// Pure mapping of a product (+ optional gamesdb release and v2 record) to PlayOut metadata and art URLs.
pub fn map_gog_product(
    product: &GogProduct,
    release: Option<&GamesDbRelease>,
    v2: Option<&GogV2Game>,
) -> ScrapedResult {
    let id = product.id.to_string();
    let game = release.and_then(|r| r.game.as_ref());
    let description = product.description.as_ref();
    let lead = html_to_text(description.and_then(|d| d.lead.as_deref()));
    let full = html_to_text(description.and_then(|d| d.full.as_deref()));
    let summary = localized(release.and_then(|r| r.summary.as_ref()))
        .or_else(|| localized(game.and_then(|g| g.summary.as_ref())));
    let rating = game.and_then(|g| g.aggregated_rating);
    let games_db_screens: Vec<String> = game
        .and_then(|g| g.screenshots.as_deref())
        .unwrap_or(&[])
        .iter()
        .filter_map(|s| games_db_image_url(Some(s), "_1600", GamesDbImageExt::Jpg))
        .filter(|u| !u.is_empty())
        .take(MAX_SCREENSHOTS)
        .collect();
    let images = product.images.as_ref();
    let links = v2.and_then(|v| v.links.as_ref());
    let v2_href = |link: Option<&GogV2Link>| -> Option<String> {
        absolute_url(link.and_then(|l| l.href.as_deref()))
    };
    let mut sources: IndexMap<String, String> = IndexMap::new();
    sources.insert("gog".to_string(), id);

    ScrapedResult {
        title: product_title(product).or_else(|| localized(release.and_then(|r| r.title.as_ref()))),
        metadata: GameMetadata {
            description: full
                .clone()
                .or_else(|| lead.clone())
                .or_else(|| summary.clone()),
            short_description: lead.or(summary),
            release_date: gog_date_part(release.and_then(|r| r.first_release_date.as_deref()))
                .or_else(|| gog_date_part(game.and_then(|g| g.first_release_date.as_deref())))
                .or_else(|| gog_date_part(product.release_date.as_deref())),
            developers: Some(names(game.and_then(|g| g.developers.as_deref()))),
            publishers: Some(names(game.and_then(|g| g.publishers.as_deref()))),
            genres: Some(
                game.and_then(|g| g.genres.as_deref())
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|g| localized(g.name.as_ref()))
                    .collect(),
            ),
            // Math.round(rating * 10) / 10
            rating: rating
                .filter(|r| (0.0..=100.0).contains(r))
                .map(|r| (r * 10.0 + 0.5).floor() / 10.0),
            links: Some(GameMetadataLinks {
                store: product
                    .links
                    .as_ref()
                    .and_then(|l| l.product_card.clone())
                    .or_else(|| {
                        product
                            .slug
                            .as_deref()
                            .filter(|slug| !slug.is_empty())
                            .map(|slug| format!("{STORE_BASE}/{slug}"))
                    }),
                ..GameMetadataLinks::default()
            }),
            sources: Some(sources),
            ..GameMetadata::default()
        },
        media: ScrapedMedia {
            cover: games_db_image_url(
                game.and_then(|g| g.vertical_cover.as_ref()),
                "",
                GamesDbImageExt::Jpg,
            )
            .or_else(|| v2_href(links.and_then(|l| l.box_art_image.as_ref()))),
            hero: games_db_image_url(
                game.and_then(|g| g.background.as_ref()),
                "_1600",
                GamesDbImageExt::Jpg,
            )
            .or_else(|| absolute_url(images.and_then(|i| i.background.as_deref())))
            .or_else(|| v2_href(links.and_then(|l| l.background_image.as_ref()))),
            logo: games_db_image_url(
                game.and_then(|g| g.logo.as_ref()),
                "_glx_logo_2x",
                GamesDbImageExt::Png,
            )
            .or_else(|| v2_href(links.and_then(|l| l.logo.as_ref())))
            .or_else(|| absolute_url(images.and_then(|i| i.logo2x.as_deref()))),
            icon: games_db_image_url(
                game.and_then(|g| g.square_icon.as_ref()),
                "_glx_square_icon_v2",
                GamesDbImageExt::Png,
            )
            .or_else(|| absolute_url(images.and_then(|i| i.icon.as_deref())))
            .or_else(|| v2_href(links.and_then(|l| l.icon.as_ref()))),
            screenshots: Some(if games_db_screens.is_empty() {
                product_screenshots(product)
            } else {
                games_db_screens
            }),
            ..ScrapedMedia::default()
        },
    }
}

// ---------------------------------------------------------------------------
// HTTP (every endpoint is keyless; responses are cached for a day)
// ---------------------------------------------------------------------------

struct CacheEntry<T> {
    at: i64,
    value: T,
}

type Cache<T> = LazyLock<Mutex<IndexMap<String, CacheEntry<Option<T>>>>>;

static PRODUCT_CACHE: Cache<GogProduct> = LazyLock::new(|| Mutex::new(IndexMap::new()));
static RELEASE_CACHE: Cache<GamesDbRelease> = LazyLock::new(|| Mutex::new(IndexMap::new()));
static V2_CACHE: Cache<GogV2Game> = LazyLock::new(|| Mutex::new(IndexMap::new()));

fn date_now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn cached<T, Fut>(
    store: &Mutex<IndexMap<String, CacheEntry<T>>>,
    key: &str,
    load: impl FnOnce() -> Fut,
) -> anyhow::Result<T>
where
    T: Clone,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    {
        let store = store.lock();
        if let Some(hit) = store.get(key) {
            if date_now() - hit.at < TTL_MS {
                return Ok(hit.value.clone());
            }
        }
    }
    let value = load().await?;
    let mut store = store.lock();
    if store.len() >= CACHE_MAX {
        store.shift_remove_index(0);
    }
    // As Map.set: a key already there keeps its place.
    store.insert(
        key.to_string(),
        CacheEntry {
            at: date_now(),
            value: value.clone(),
        },
    );
    Ok(value)
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpError>()
        .is_some_and(|http| http.status as i64 == 404)
}

fn http_options(retries: u32) -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(20_000),
        retries: Some(retries),
        ..HttpOptions::default()
    }
}

/// The product record, or None when GOG answers 404 for the id.
pub async fn load_gog_product(id: &str) -> anyhow::Result<Option<GogProduct>> {
    cached(&PRODUCT_CACHE, id, || async {
        take().await;
        let url = format!("{PRODUCTS_API}/{id}?expand=description,screenshots");
        match http_json::<Value>(&url, RequestInit::default(), http_options(2)).await {
            // `product && typeof product === 'object' && product.id !== undefined ? product : null`
            Ok(product) => {
                if product.get("id").is_some() {
                    Ok(Some(serde_json::from_value::<GogProduct>(product)?))
                } else {
                    Ok(None)
                }
            }
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
}

/// `value && typeof value === 'object' ? value : null`, read as `T` (a list has none of the fields read).
fn object_as<T: DeserializeOwned + Default>(value: Value) -> anyhow::Result<Option<T>> {
    match value {
        Value::Object(_) => Ok(Some(serde_json::from_value::<T>(value)?)),
        Value::Array(_) => Ok(Some(T::default())),
        _ => Ok(None),
    }
}

/// GOG Galaxy's cross-store record for the product (developers, genres, rating, Galaxy art); None when unavailable.
/// Only a genuine 404 is remembered as "no data": a 5xx, 429, timeout or network error is not cached, so the next
/// scrape (or a forced refresh) asks again instead of leaving the game without credits and Galaxy art for a day.
pub async fn load_games_db_release(id: &str) -> Option<GamesDbRelease> {
    let loaded = cached(&RELEASE_CACHE, id, || async {
        take().await;
        let url = format!("{GAMESDB_API}/{id}");
        match http_json::<Value>(&url, RequestInit::default(), http_options(1)).await {
            Ok(release) => object_as::<GamesDbRelease>(release),
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await;
    match loaded {
        Ok(release) => release,
        Err(err) => {
            LOG.debug(format!(
                "gamesdb unavailable for {id}: {}",
                describe_error(&err)
            ));
            None
        }
    }
}

/// Same caching rule as load_games_db_release: 404 is cached, transient failures are not.
async fn load_gog_v2(id: &str) -> Option<GogV2Game> {
    let loaded = cached(&V2_CACHE, id, || async {
        take().await;
        let url = format!("{V2_API}/{id}?locale=en-US");
        match http_json::<Value>(&url, RequestInit::default(), http_options(1)).await {
            Ok(v2) => object_as::<GogV2Game>(v2),
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await;
    match loaded {
        Ok(v2) => v2,
        Err(err) => {
            LOG.debug(format!(
                "v2 record unavailable for {id}: {}",
                describe_error(&err)
            ));
            None
        }
    }
}

/// What `encodeURIComponent` leaves as written, besides letters and digits: - _ . ! ~ * ' ( )
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

async fn search_catalog(query: &str) -> anyhow::Result<Vec<MetadataCandidate>> {
    take().await;
    let url = format!(
        "{CATALOG_API}?limit={MAX_SEARCH_RESULTS}&query=like:{}&order=desc:score&productType=in:game",
        encode_uri_component(query)
    );
    let res = http_json::<Value>(&url, RequestInit::default(), http_options(1)).await?;
    let mut out: Vec<MetadataCandidate> = Vec::new();
    let products = res.get("products").and_then(Value::as_array);
    for p in products.map(Vec::as_slice).unwrap_or(&[]) {
        // `p.id === undefined ? '' : String(p.id)`
        let id = match p.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => js_number_text(n),
            _ => String::new(),
        };
        let title = p.get("title").and_then(Value::as_str).unwrap_or("");
        if !DIGITS.is_match(&id) || title.is_empty() {
            continue;
        }
        out.push(MetadataCandidate {
            scraper: ScraperId::Gog,
            external_id: id,
            title: title.to_string(),
            by_id: None,
            alt_titles: None,
            release_date: gog_date_part(p.get("releaseDate").and_then(Value::as_str)),
            platform: Some("PC".to_string()),
            platform_ids: None,
            cover: absolute_url(p.get("coverVertical").and_then(Value::as_str)),
        });
        if out.len() >= MAX_SEARCH_RESULTS {
            break;
        }
    }
    Ok(out)
}

async fn candidate_for(id: &str) -> anyhow::Result<Option<MetadataCandidate>> {
    let Some(product) = load_gog_product(id).await? else {
        return Ok(None);
    };
    let release = load_games_db_release(id).await;
    let release = release.as_ref();
    Ok(Some(MetadataCandidate {
        scraper: ScraperId::Gog,
        external_id: id.to_string(),
        title: product_title(&product)
            .or_else(|| localized(release.and_then(|r| r.title.as_ref())))
            .unwrap_or_else(|| format!("GOG product {id}")),
        by_id: None,
        alt_titles: None,
        release_date: gog_date_part(release.and_then(|r| r.first_release_date.as_deref()))
            .or_else(|| gog_date_part(product.release_date.as_deref())),
        platform: Some("PC".to_string()),
        platform_ids: None,
        cover: games_db_image_url(
            release
                .and_then(|r| r.game.as_ref())
                .and_then(|g| g.vertical_cover.as_ref()),
            "_glx_vertical_cover",
            GamesDbImageExt::Jpg,
        ),
    }))
}

/// GOG scraper (keyless): `api.gog.com/products` for descriptions and store art, `gamesdb.gog.com` for
/// developers, genres, ratings and Galaxy-style art, and the public catalog for free-text searches.
#[derive(Debug, Clone, Copy, Default)]
pub struct GogScraper;

/// The one GOG scraper (`gogScraper`).
pub static GOG_SCRAPER: LazyLock<Arc<GogScraper>> = LazyLock::new(|| Arc::new(GogScraper));

impl GogScraper {
    pub const ID: ScraperId = ScraperId::Gog;
    pub const ID_ONLY: bool = true;

    pub fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    pub async fn search(
        &self,
        game: &Game,
        _settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let q = query.map(js_trim).unwrap_or("");
        if !q.is_empty() {
            return search_catalog(q).await;
        }
        let Some(id) = gog_product_id_of(game) else {
            return Ok(Vec::new());
        };
        Ok(match candidate_for(&id).await? {
            Some(candidate) => vec![MetadataCandidate {
                by_id: Some(true),
                ..candidate
            }],
            None => Vec::new(),
        })
    }

    pub async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        _settings: &Settings,
        _kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let id = js_trim(&candidate.external_id);
        if !DIGITS.is_match(id) {
            bail!("Invalid GOG product id \"{}\"", candidate.external_id);
        }
        let Some(product) = load_gog_product(id).await? else {
            bail!("GOG has no product {id} ({})", game.title);
        };
        let release = load_games_db_release(id).await;
        let has_cover_template = release
            .as_ref()
            .and_then(|r| r.game.as_ref())
            .and_then(|g| g.vertical_cover.as_ref())
            .and_then(|c| c.url_format.as_deref())
            .is_some_and(|format| !format.is_empty());
        let v2 = if has_cover_template {
            None
        } else {
            load_gog_v2(id).await
        };
        Ok(map_gog_product(&product, release.as_ref(), v2.as_ref()))
    }
}

// PORT-NOTE: the scraper's logic lives in the inherent methods above (the trait only forwards to them), so this file
// and its tests do not depend on how the trait spells its optional members.
#[async_trait]
impl Scraper for GogScraper {
    fn id(&self) -> ScraperId {
        GogScraper::ID
    }

    fn id_only(&self) -> bool {
        GogScraper::ID_ONLY
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        GogScraper::is_configured(self, settings)
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        GogScraper::search(self, game, settings, query).await
    }

    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        GogScraper::fetch(self, game, candidate, settings, kinds).await
    }
}

/// Test hook: forget cached responses.
pub fn clear_gog_caches() {
    PRODUCT_CACHE.lock().clear();
    RELEASE_CACHE.lock().clear();
    V2_CACHE.lock().clear();
}
