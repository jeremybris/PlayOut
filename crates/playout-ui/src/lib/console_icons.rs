//! Console pictures for Filters > Platform (the user's "HD Video Games" set plus the pictures they added later in
//! scripts/console-icons-extra, scaled to 96 px; scripts/build-console-icons.ps1 makes them). `console-icons.json` maps
//! an emulation system id to its picture; regional twins share one (megadrivejp is the Genesis, the Android variants
//! share Android's). A system without one gets ConsoleIcon's generic controller. The port of lib/consoleIcons.ts.

use std::collections::HashMap;
use std::sync::LazyLock;

use indexmap::IndexMap;

use crate::assets;

/// console-icons.json: system id -> the file name of its picture, without ".png".
pub(super) static ICON_BY_SYSTEM: LazyLock<IndexMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/lib/console-icons.json"))
        .expect("console-icons.json is a map of strings")
});

static URL_BY_SLUG: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    assets::glob("console-icons", "png")
        .into_iter()
        .map(|file| (file.stem, file.url))
        .collect()
});

/// The console picture of an emulation system id, or `None` when it has none.
pub fn console_icon(system_id: Option<&str>) -> Option<String> {
    let slug = ICON_BY_SYSTEM.get(system_id?)?;
    URL_BY_SLUG.get(slug).cloned()
}
