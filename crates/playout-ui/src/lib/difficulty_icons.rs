//! Difficulty pictures for Filters > Difficulty (the user's "Difficulty Icons" set, scaled to 96 px;
//! scripts/build-difficulty-icons.ps1 makes them), one per shared difficulty DIFFICULTY_IDS id, from "Story" to
//! "Impossible". The port of lib/difficultyIcons.ts.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::assets;

static URL_BY_DIFFICULTY: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    assets::glob("difficulty-icons", "png")
        .into_iter()
        .map(|file| (file.stem, file.url))
        .collect()
});

/// The picture of a Filters > Difficulty level id, or `None` when it has none.
pub fn difficulty_icon(difficulty_id: Option<&str>) -> Option<String> {
    URL_BY_DIFFICULTY.get(difficulty_id?).cloned()
}
