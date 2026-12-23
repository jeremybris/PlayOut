//! Emulation systems' logos (the user's "Dark - Color" set, trimmed and scaled to 96 px tall), shown in a light plate
//! instead of the round badge wherever a ROM game's platform badge appears. `system-logos.json` maps an ES-DE system
//! id to its logo file; regional twins share one (megadrivejp is Sega Mega Drive). Systems without one keep the badge.
//! The port of lib/systemLogos.ts.

use std::collections::HashMap;
use std::sync::LazyLock;

use indexmap::IndexMap;

use crate::assets;

/// system-logos.json: system id -> the file name of its logo, without ".png".
pub(super) static LOGO_BY_SYSTEM: LazyLock<IndexMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/lib/system-logos.json"))
        .expect("system-logos.json is a map of strings")
});

static URL_BY_SLUG: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    assets::glob("system-logos", "png")
        .into_iter()
        .map(|file| (file.stem, file.url))
        .collect()
});

/// The logo of an emulation system (an ES-DE system id), or `None` when it has none.
pub fn system_logo(system_id: Option<&str>) -> Option<String> {
    let slug = LOGO_BY_SYSTEM.get(system_id?)?;
    URL_BY_SLUG.get(slug).cloned()
}
