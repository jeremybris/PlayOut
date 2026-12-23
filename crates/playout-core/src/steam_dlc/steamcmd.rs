// A Steam game's DLC from public, keyless sources:
// - api.steamcmd.net mirrors Steam's own app info: `extended.listofdlc` lists the DLC, each depot with `dlcappid`
//   is that DLC's content (Windows / English or language-neutral depots, public branch, as store_sizes.rs counts a
//   game), `config.optionaldlc` marks opt-in content and `depots.appmanagesdlc` a game that manages its DLC itself.
// - Steam's IStoreBrowseService/GetItems names them, 100 a request.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};

use crate::scrapers::http::{http_json, HttpOptions, Limiter, RateLimiter};
use crate::scrapers::review_scores::{STEAM_ITEMS_URL, STEAM_REVIEWS_BATCH, STEAM_REVIEWS_LIMITER};
use crate::scrapers::store_sizes::{STEAMCMD_INFO, STEAMCMD_LIMITER};
use crate::util::text::js_trim;
use crate::util::vdf::{vdf_number, VdfValue};

use super::acf::{parse_id_list, positive_integer, positive_integer_text};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamcmdDlc {
    pub app_id: i64,
    /// Bytes of its Windows content; None when it has no depot of its own (it only unlocks).
    pub size_bytes: Option<i64>,
    /// Opt-in content or DLC the game manages itself: only Steam's own page changes it.
    pub steam_only: bool,
}

/// `{ status?, data?: { "<appid>": { extended?: { listofdlc? }, depots?: { .. } } } }`.
// PORT-NOTE: the TypeScript interfaces (SteamcmdAnswer, AppInfo, Depot, ItemsAnswer) only described JSON nobody
// checked. It stays JSON here, so a field of an unexpected type counts as absent instead of failing the answer.
pub type SteamcmdAnswer = Value;

/// JavaScript's `Number(value)` of a JSON text or number; None when it is no finite number.
fn number_of(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(text) => vdf_number(&VdfValue::from(text.as_str())),
        _ => None,
    }
}

fn id_of(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(text) => positive_integer_text(text),
        other => number_of(Some(other)).and_then(positive_integer),
    }
}

/// `depot.config?.<field>?.trim()`, None when absent or empty.
fn config_text<'a>(depot: &'a Value, field: &str) -> Option<&'a str> {
    let text = js_trim(depot.get("config")?.get(field)?.as_str()?);
    (!text.is_empty()).then_some(text)
}

/// Where JavaScript lists an object's key: whole-number keys first, ascending, then the rest as written.
fn js_key_rank(key: &str) -> (bool, u32) {
    let canonical = key == "0" || !key.starts_with('0');
    match key.parse::<u32>() {
        Ok(n) if canonical && n != u32::MAX => (false, n),
        _ => (true, 0),
    }
}

struct DepotSize<'a> {
    size: f64,
    arch: Option<&'a str>,
}

/// The game's DLC from its steamcmd app info, in the order Steam lists them (unlisted DLC with depots last).
pub fn parse_steamcmd_dlc(answer: &SteamcmdAnswer, app_id: i64) -> Vec<SteamcmdDlc> {
    let info = answer
        .get("data")
        .and_then(|data| data.get(app_id.to_string()));
    let listed = info
        .and_then(|info| info.get("extended")?.get("listofdlc")?.as_str())
        .unwrap_or_default();
    let mut ids = parse_id_list(Some(listed));
    ids.retain(|id| *id != app_id);
    let depots = info.and_then(|info| info.get("depots")?.as_object());
    let app_manages = match depots.and_then(|depots| depots.get("appmanagesdlc")) {
        Some(Value::String(text)) => text == "1",
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    };
    let mut entries: Vec<(&String, &Value)> = depots
        .into_iter()
        .flatten()
        .filter(|(key, depot)| {
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) && depot.is_object()
        })
        .collect();
    entries.sort_by_key(|(key, _)| js_key_rank(key));

    let mut sizes: HashMap<i64, Vec<DepotSize<'_>>> = HashMap::new();
    let mut optional: HashSet<i64> = HashSet::new();
    for (_, depot) in entries {
        if let Some(opt) = id_of(depot.get("config").and_then(|c| c.get("optionaldlc"))) {
            optional.insert(opt);
        }
        let Some(dlc) = id_of(depot.get("dlcappid")).filter(|dlc| *dlc != app_id) else {
            continue;
        };
        if !ids.contains(&dlc) {
            ids.push(dlc);
        }
        if config_text(depot, "oslist").is_some_and(|os| !os.split(',').any(|os| os == "windows")) {
            continue;
        }
        if config_text(depot, "language").is_some_and(|language| language != "english") {
            continue;
        }
        if depot.pointer("/config/lowviolence").and_then(Value::as_str) == Some("1") {
            continue;
        }
        let Some(size) =
            number_of(depot.pointer("/manifests/public/size")).filter(|size| *size > 0.0)
        else {
            continue;
        };
        sizes.entry(dlc).or_default().push(DepotSize {
            size,
            arch: config_text(depot, "osarch"),
        });
    }
    ids.into_iter()
        .map(|id| {
            let list = sizes.get(&id).map(Vec::as_slice).unwrap_or_default();
            // A DLC that ships 32- and 64-bit depots installs the 64-bit ones on a 64-bit Windows.
            let has_64 = list.iter().any(|d| d.arch == Some("64"));
            let total: f64 = list
                .iter()
                .filter(|d| !(has_64 && d.arch == Some("32")))
                .map(|d| d.size)
                .sum();
            SteamcmdDlc {
                app_id: id,
                size_bytes: (total > 0.0).then_some(total as i64),
                steam_only: app_manages || optional.contains(&id),
            }
        })
        .collect()
}

fn http_options(limiter: &Arc<RateLimiter>) -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(20_000),
        retries: Some(1),
        limiter: Some(Arc::clone(limiter) as Arc<dyn Limiter>),
        ..HttpOptions::default()
    }
}

/// The DLC of a Steam app from api.steamcmd.net. Fails on network errors and on steamcmd.net's own failures.
pub async fn fetch_steamcmd_dlc(app_id: i64) -> anyhow::Result<Vec<SteamcmdDlc>> {
    let answer = http_json::<SteamcmdAnswer>(
        &format!("{STEAMCMD_INFO}/{app_id}"),
        None,
        http_options(&STEAMCMD_LIMITER),
    )
    .await?;
    match answer.get("status") {
        Some(Value::String(status)) if status == "success" => {
            Ok(parse_steamcmd_dlc(&answer, app_id))
        }
        None | Some(Value::Null) => anyhow::bail!("api.steamcmd.net: no answer"),
        Some(Value::String(status)) => anyhow::bail!("api.steamcmd.net: {status}"),
        Some(status) => anyhow::bail!("api.steamcmd.net: {status}"),
    }
}

/// App id -> store name from a GetItems answer (items Steam does not know are left out).
pub fn parse_item_names(answer: &Value) -> HashMap<i64, String> {
    let items = answer
        .pointer("/response/store_items")
        .and_then(Value::as_array);
    let mut names = HashMap::new();
    for item in items.into_iter().flatten() {
        let id = item
            .get("appid")
            .filter(|id| !id.is_null())
            .or_else(|| item.get("id"))
            .and_then(Value::as_i64);
        let name = item.get("name").and_then(Value::as_str).map(js_trim);
        let known = item
            .get("success")
            .is_none_or(|success| success.as_f64() == Some(1.0));
        if let (Some(id), Some(name), true) = (id, name.filter(|name| !name.is_empty()), known) {
            names.insert(id, name.to_string());
        }
    }
    names
}

/// The characters JavaScript's `encodeURIComponent` escapes.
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

pub fn item_names_url(app_ids: &[i64]) -> String {
    let ids: Vec<Value> = app_ids.iter().map(|id| json!({ "appid": id })).collect();
    let input = json!({
        "ids": ids,
        "context": { "language": "english", "country_code": "US" },
        "data_request": {}
    })
    .to_string();
    format!(
        "{STEAM_ITEMS_URL}?input_json={}",
        utf8_percent_encode(&input, URI_COMPONENT)
    )
}

/// Store names of Steam apps, 100 a request. Fails on network errors.
pub async fn fetch_item_names(app_ids: &[i64]) -> anyhow::Result<HashMap<i64, String>> {
    let mut names = HashMap::new();
    for batch in app_ids.chunks(STEAM_REVIEWS_BATCH) {
        let answer = http_json::<Value>(
            &item_names_url(batch),
            None,
            http_options(&STEAM_REVIEWS_LIMITER),
        )
        .await?;
        names.extend(parse_item_names(&answer));
    }
    Ok(names)
}
