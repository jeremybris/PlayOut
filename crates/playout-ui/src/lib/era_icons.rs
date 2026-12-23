//! Era pictures for Filters > Release (the user's "Gaming Epoch Icons" set, scaled to 96 px;
//! scripts/build-era-icons.ps1 makes them), one per RELEASE_ERAS id: an Earth globe, from 8 x 8 pixels for "Before
//! 1990" to photoreal for "2025-Present". The port of lib/eraIcons.ts.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::assets;

static URL_BY_ERA: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    assets::glob("era-icons", "png")
        .into_iter()
        .map(|file| (file.stem, file.url))
        .collect()
});

/// The picture of a Filters > Release era id, or `None` when it has none.
pub fn era_icon(era_id: Option<&str>) -> Option<String> {
    URL_BY_ERA.get(era_id?).cloned()
}
