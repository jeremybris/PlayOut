// Sizes of games that are not installed, from public APIs that need no key (ARCHITECTURE.md §4.11).
// - Steam: api.steamcmd.net mirrors Steam's own app info (what the Steam client reads before an install): every depot
//   with its installed size. The Windows depots the client would install for an English user add up to the install.
// - GOG: the product API lists each installer with its total size (the download; the install is about the same).
// Epic's sizes need the Epic sign-in (epic_sizes.rs); EA, Ubisoft, Battle.net and Xbox publish nothing comparable.
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::http::{build_url, http_json, HttpError, HttpOptions, RateLimiter};
use crate::util::text::js_trim;

pub const STEAMCMD_INFO: &str = "https://api.steamcmd.net/v1/info";
const GOG_PRODUCT: &str = "https://api.gog.com/products";

/// In tests the limiters never wait: rate limiting is covered by http_tests.rs, here it would only slow the suite down
/// (the TS tests mock the class the same way).
fn limiter(per_second: f64, burst: f64) -> Arc<RateLimiter> {
    Arc::new(if cfg!(test) {
        RateLimiter::new(1e9, 1e9)
    } else {
        RateLimiter::new(per_second, burst)
    })
}

/// A free community service and a public API: one request at a time, well apart.
pub static STEAMCMD_LIMITER: LazyLock<Arc<RateLimiter>> = LazyLock::new(|| limiter(4.0, 4.0));
static GOG_LIMITER: LazyLock<Arc<RateLimiter>> = LazyLock::new(|| limiter(4.0, 4.0));

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn http_options(timeout_ms: u64) -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(timeout_ms),
        retries: Some(1),
        ..HttpOptions::default()
    }
}

/// A JSON value as a JavaScript condition reads it.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// The trimmed text of a field; None when it is absent, empty or not a string.
fn trimmed<'a>(object: Option<&'a Value>, field: &str) -> Option<&'a str> {
    let text = js_trim(object?.get(field)?.as_str()?);
    (!text.is_empty()).then_some(text)
}

/// `field === '1'`.
fn flag(object: Option<&Value>, field: &str) -> bool {
    object
        .and_then(|o| o.get(field))
        .and_then(Value::as_str)
        .is_some_and(|text| text == "1")
}

/// `Number(size)` of a manifest's size, when it is a usable one (finite, above zero).
fn size_of(size: Option<&Value>) -> Option<f64> {
    let size = match size? {
        Value::Number(n) => n.as_f64()?,
        Value::String(text) => js_trim(text).parse::<f64>().ok()?,
        _ => return None,
    };
    (size.is_finite() && size > 0.0).then_some(size)
}

/// A depot the install would download. `windows`: the depot says it is for Windows (an OS list naming it); the others
/// say nothing about their OS.
#[derive(Clone, Copy)]
struct UsableDepot<'a> {
    arch: Option<&'a str>,
    size: f64,
    windows: bool,
}

/// The bytes the Steam client installs for `app_id` on Windows in English: the base game's depots (no DLC, optional,
/// shared redistributable or other-language depots), the 64-bit ones when the game ships both. None when Steam lists
/// no such depot (a game Steam can't install, an app with private depots).
pub fn steam_install_bytes(depots: Option<&Map<String, Value>>) -> Option<i64> {
    let mut usable: Vec<UsableDepot<'_>> = Vec::new();
    // A depot borrowed from another app (an edition reusing the original's content) lists no size here: the sum would
    // be a small fraction of the install, so there is no exact answer.
    let mut borrowed = false;
    for (key, depot) in depots? {
        if !is_digits(key) || !depot.is_object() {
            continue;
        }
        // Shared redistributables (DirectX, VC++) are installed once for every game; not this game's size.
        if truthy(depot.get("dlcappid"))
            || flag(Some(depot), "optional")
            || flag(Some(depot), "sharedinstall")
        {
            continue;
        }
        let config = depot.get("config");
        let os = trimmed(config, "oslist");
        if os.is_some_and(|os| !os.split(',').any(|name| name == "windows")) {
            continue;
        }
        if trimmed(config, "language").is_some_and(|language| language != "english") {
            continue;
        }
        if flag(config, "lowviolence") {
            continue;
        }
        // The Steam Deck's own build of the game (METAL GEAR SOLID 2 Master Collection ships one beside the Windows
        // depots): a Windows PC never downloads it.
        if flag(config, "steamdeck") {
            continue;
        }
        if truthy(depot.get("depotfromapp")) {
            borrowed = true;
            continue;
        }
        let manifest = depot.get("manifests").and_then(|m| m.get("public"));
        let Some(size) = size_of(manifest.and_then(|m| m.get("size"))) else {
            continue;
        };
        usable.push(UsableDepot {
            arch: trimmed(config, "osarch"),
            size,
            windows: os.is_some(),
        });
    }
    let has64 = usable.iter().any(|d| d.arch == Some("64"));
    usable.retain(|d| !(has64 && d.arch == Some("32")));
    let total: f64 = without_alternative_copies(usable)
        .iter()
        .map(|d| d.size)
        .sum();
    // PORT-NOTE: whole bytes (Steam lists nothing else); JS kept whatever number the text held.
    (total > 0.0 && !borrowed).then_some(total.round() as i64)
}

/// How close in size to the Windows depot an unmarked depot must be to look like another copy of the whole game.
const COPY_MIN_SHARE: f64 = 0.5;
const COPY_MAX_SHARE: f64 = 2.0;

/// Drops the depots that are other versions of the game rather than parts of it. Some games (Black Desert: one depot
/// marked Windows, 94.6 GB, and eight unmarked ones of 62-97 GB, its regional clients) list every version's files as
/// depots with nothing to tell them apart; Steam installs only the ones in the package the account owns, which the
/// app info does not say. When a depot is marked for Windows and two or more unmarked depots are each about its size
/// (half to double), the unmarked ones are taken for such copies and only the Windows depots are counted.
///
/// A game split into parts keeps all of them: its Windows depot is usually the small program and the unmarked ones the
/// much larger content (Call of Duty: Modern Warfare Remastered: 0.03 GB against 4.6-35 GB; Wolfenstein II, Dota 2),
/// or there is a single unmarked content depot. Checked against 400 Steam games of a real library.
fn without_alternative_copies(depots: Vec<UsableDepot<'_>>) -> Vec<UsableDepot<'_>> {
    let (marked, unmarked): (Vec<_>, Vec<_>) = depots.iter().copied().partition(|d| d.windows);
    if marked.is_empty() || unmarked.len() < 2 {
        return depots;
    }
    let largest_marked = marked.iter().map(|d| d.size).fold(0.0, f64::max);
    let copies = unmarked.iter().all(|d| {
        d.size >= largest_marked * COPY_MIN_SHARE && d.size <= largest_marked * COPY_MAX_SHARE
    });
    if copies {
        marked
    } else {
        depots
    }
}

/// Installed size of a Steam app from api.steamcmd.net; None when it lists none. Fails on network errors.
pub async fn steamcmd_install_size(app_id: i64) -> anyhow::Result<Option<i64>> {
    STEAMCMD_LIMITER.take().await;
    let info: Value = http_json(
        &format!("{STEAMCMD_INFO}/{app_id}"),
        None,
        http_options(20_000),
    )
    .await?;
    // steamcmd.net reports its own failures (Steam unreachable) as status 'failed': a failure, not "no size".
    match info.get("status") {
        Some(Value::String(status)) if status == "success" => {}
        Some(Value::String(status)) => anyhow::bail!("api.steamcmd.net: {status}"),
        None | Some(Value::Null) => anyhow::bail!("api.steamcmd.net: no answer"),
        Some(other) => anyhow::bail!("api.steamcmd.net: {other}"),
    }
    Ok(steam_install_bytes(
        info.get("data")
            .and_then(|data| data.get(app_id.to_string()))
            .and_then(|app| app.get("depots"))
            .and_then(Value::as_object),
    ))
}

/// The size of a GOG game's Windows installer (English when there is a choice); None when GOG lists none. `product`:
/// the product API's answer with `expand=downloads`.
pub fn gog_installer_bytes(product: Option<&Value>) -> Option<i64> {
    let installers = product?.get("downloads")?.get("installers")?.as_array()?;
    let windows: Vec<(&Value, f64)> = installers
        .iter()
        .filter(|i| i.get("os").and_then(Value::as_str) == Some("windows"))
        .filter_map(|i| {
            let size = i.get("total_size")?.as_f64()?;
            (size > 0.0).then_some((i, size))
        })
        .collect();
    windows
        .iter()
        .find(|(i, _)| i.get("language").and_then(Value::as_str) == Some("en"))
        .or_else(|| windows.first())
        .map(|(_, size)| *size as i64)
}

/// The installer size of a GOG product; None when GOG lists none or has no such product.
pub async fn gog_install_size(product_id: &str) -> anyhow::Result<Option<i64>> {
    if !is_digits(product_id) {
        return Ok(None);
    }
    GOG_LIMITER.take().await;
    let url = build_url(
        &format!("{GOG_PRODUCT}/{product_id}"),
        &[("expand", "downloads".into())],
    )?;
    match http_json::<Value>(&url, None, http_options(20_000)).await {
        Ok(product) => Ok(gog_installer_bytes(Some(&product))),
        // A product GOG no longer sells answers 404: no size, not a failure to retry.
        Err(err)
            if err
                .downcast_ref::<HttpError>()
                .is_some_and(|http| http.status == 404) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

const STEAM_SEARCH: &str = "https://store.steampowered.com/api/storesearch/";
/// Shares Steam's unofficial store limit (about 200 calls per 5 minutes) with appdetails; stay far below it.
static SEARCH_LIMITER: LazyLock<Arc<RateLimiter>> = LazyLock::new(|| limiter(0.5, 1.0));

static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{M}").expect("static regex"));
static NOT_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("static regex"));

/// A title reduced for comparing the same game across stores: no trademark signs, edition-neutral punctuation, case
/// or accents. "DOOM Eternal™" and "Doom Eternal" match; "Hades" and "Hades II" do not.
pub fn same_game_key(title: &str) -> String {
    // The signs go first: NFKD would turn ™ into the letters "TM".
    let plain: String = title
        .chars()
        .filter(|c| !matches!(c, '™' | '®' | '©'))
        .nfkd()
        .collect();
    let lower = MARKS
        .replace_all(&plain, "")
        .to_lowercase()
        .replace('&', " and ");
    NOT_WORD.replace_all(&lower, " ").trim().to_string()
}

/// The Steam app with exactly this title (Steam's store search, keyless); None when Steam sells no game by that name.
/// Only an exact title match counts: a sequel or a bundle with a longer name is not the same game.
pub async fn steam_app_id_by_title(title: &str) -> anyhow::Result<Option<i64>> {
    let key = same_game_key(title);
    if key.is_empty() {
        return Ok(None);
    }
    SEARCH_LIMITER.take().await;
    let url = build_url(
        STEAM_SEARCH,
        &[
            ("term", title.into()),
            ("l", "english".into()),
            ("cc", "US".into()),
        ],
    )?;
    let result: Value = http_json(&url, None, http_options(15_000)).await?;
    let matches: Vec<i64> = result
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("app"))
        .filter(|i| same_game_key(i.get("name").and_then(Value::as_str).unwrap_or("")) == key)
        .filter_map(|i| i.get("id")?.as_i64())
        .collect();
    // Two Steam games with the same name (a remake and its original, "Dead Space" 2008 / 2023): no way to tell which
    // one this is, so no size rather than the wrong one.
    Ok(match matches[..] {
        [only] => Some(only),
        _ => None,
    })
}
