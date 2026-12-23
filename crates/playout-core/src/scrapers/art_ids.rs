// Art ids (docs/ARCHITECTURE.md §4.6 "Art pipeline", "Ids"): every id the local caches and direct sources can key
// on, collected once per game from `source` + `externalId`, the `extra` keys the providers and importers already
// write, and `metadata.sources`, so a GOG or Epic game a scraper matched to a Steam appid is looked up in the Steam
// caches too. ROMs carry `romSystemId` + `romName` for the ES-DE / Playnite media folders.
use playout_shared::types::{Game, SourceId};
use serde_json::Value;

use super::types::ArtIds;
use crate::util::text::js_trim;

/// `String(n)` for the numbers an `extra` value can hold: whole numbers without a fraction, as JavaScript writes them.
fn number_text(n: &serde_json::Number) -> Option<String> {
    if let Some(i) = n.as_i64() {
        return Some(i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return Some(u.to_string());
    }
    let f = n.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        return Some((f as i64).to_string());
    }
    Some(f.to_string())
}

fn text_str(value: &str) -> Option<String> {
    let trimmed = js_trim(value);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(n) => number_text(n),
        Value::String(s) => text_str(s),
        _ => None,
    }
}

fn app_id_text(s: Option<String>) -> Option<i64> {
    let s = s?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // PORT-NOTE: a run of digits too long for an i64 is no app id (JS read it as a float and kept it).
    let n: i64 = s.parse().ok()?;
    if n > 0 {
        Some(n)
    } else {
        None
    }
}

fn app_id(value: Option<&Value>) -> Option<i64> {
    app_id_text(text(value))
}

/// Node's `path.basename` of a path whose separators are all '/'.
fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

/// Node's `path.extname` of a base name: from its last dot, none for a name that only starts with one.
fn extname(name: &str) -> &str {
    if name == ".." {
        return "";
    }
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i..],
    }
}

pub fn art_ids_of(game: &Game) -> ArtIds {
    let extra = game.extra.as_ref();
    let extra_of = |key: &str| -> Option<&Value> { extra.and_then(|e| e.get(key)) };
    let sources = game.metadata.sources.as_ref();
    let source_of = |key: &str| -> Option<String> {
        sources.and_then(|s| s.get(key)).and_then(|v| text_str(v))
    };
    let mut ids = ArtIds::default();

    match game.source {
        SourceId::Steam => ids.steam_app_id = app_id_text(text_str(&game.external_id)),
        SourceId::Gog => ids.gog_product_id = text_str(&game.external_id),
        SourceId::Epic => ids.epic_app_name = text_str(&game.external_id),
        SourceId::Ea => ids.ea_offer_id = text_str(&game.external_id),
        SourceId::Xbox => ids.xbox_store_id = text_str(&game.external_id),
        SourceId::Battlenet => ids.battlenet_code = text_str(&game.external_id),
        SourceId::Ubisoft => ids.ubisoft_id = text_str(&game.external_id),
        SourceId::Rom => {
            ids.rom_system_id = text_str(&game.platform_id);
            let file = game.rom_path.as_deref().unwrap_or(&game.external_id);
            let file = file.replace('\\', "/");
            let name = basename(&file);
            let stem = &name[..name.len() - extname(name).len()];
            ids.rom_name = text_str(stem).or_else(|| text_str(name));
            // ES-DE mirrors a ROM's sub-folder in its media folders: media/ps2/covers/Favorites 1/Game.png.
            let external = game.external_id.replace('\\', "/");
            let parts: Vec<&str> = external.split('/').filter(|p| !p.is_empty()).collect();
            let rel = if parts.len() > 2 {
                parts[1..parts.len() - 1].join("/")
            } else {
                String::new()
            };
            ids.rom_rel_dir = text_str(&rel);
        }
        _ => {}
    }

    // `extra` keys written by providers/* and accounts/* (ARCHITECTURE.md §4.6); they win over the source id above
    // because they are the store's own canonical id (EA aliases, Xbox product ids).
    ids.steam_app_id = app_id(extra_of("steamAppId")).or(ids.steam_app_id);
    ids.gog_product_id = text(extra_of("gogProductId")).or(ids.gog_product_id.take());
    ids.epic_namespace = text(extra_of("epicNamespace"));
    ids.epic_catalog_item_id = text(extra_of("epicCatalogItemId"));
    ids.epic_app_name = text(extra_of("epicAppName")).or(ids.epic_app_name.take());
    ids.ea_offer_id = text(extra_of("eaOfferId")).or(ids.ea_offer_id.take());
    ids.xbox_store_id = text(extra_of("storeId")).or(ids.xbox_store_id.take());
    ids.xbox_title_id = text(extra_of("titleId"));
    ids.ubisoft_id = text(extra_of("ubisoftId")).or(ids.ubisoft_id.take());

    // Scraper matches: a Steam appid or GOG id found for a non-store game opens that store's caches and CDN too.
    if ids.steam_app_id.is_none() {
        ids.steam_app_id = app_id_text(source_of("steam"));
    }
    if ids.gog_product_id.is_none() {
        ids.gog_product_id = source_of("gog");
    }
    ids.igdb_id = source_of("igdb");
    ids.steam_grid_db_id = source_of("steamgriddb");

    ids
}
