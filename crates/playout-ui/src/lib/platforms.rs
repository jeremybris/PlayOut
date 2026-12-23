//! Platform lookups. Platforms come from the library snapshot (one row per store, 'pc', and each system with games).
//!
//! It also gives the UI the text comparison JavaScript has built in (`localeCompare`, `Intl.Collator`):
//! [`locale_compare`] and [`base_collator`].

use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{Game, Platform, PlatformKind, SourceId, StoreSourceId};

pub use playout_shared::collation::{base_collator, locale_compare};

/// Find a platform row by id.
pub fn find_platform<'a>(id: &str, platforms: &'a [Platform]) -> Option<&'a Platform> {
    platforms.iter().find(|p| p.id == id)
}

/// Display name for a platform id; unknown ids are shown capitalised ('snes' -> 'Snes').
pub fn platform_name(id: &str, platforms: &[Platform]) -> String {
    if let Some(platform) = find_platform(id, platforms) {
        return platform.name.clone();
    }
    let mut chars = id.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Platform row for a game, or a synthetic one so the badge and row header always have something to show.
pub fn platform_for_game(game: &Game, platforms: &[Platform]) -> Platform {
    find_platform(&game.platform_id, platforms)
        .cloned()
        .unwrap_or_else(|| synthetic_platform(&game.platform_id))
}

/// Placeholder platform used when a game's platformId has no row yet (e.g. mid-scan).
pub fn synthetic_platform(id: &str) -> Platform {
    Platform {
        id: id.to_string(),
        name: platform_name(id, &[]),
        short_name: None,
        kind: PlatformKind::Pc,
        icon: "gamepad-2".to_string(),
        sort_order: 9999,
        manufacturer: None,
        release_year: None,
    }
}

/// Platforms ordered as rows should appear: by sortOrder, then name.
pub fn sort_platforms(platforms: &[Platform]) -> Vec<Platform> {
    let mut sorted = platforms.to_vec();
    sorted.sort_by(|a, b| {
        a.sort_order
            .cmp(&b.sort_order)
            .then_with(|| locale_compare(&a.name, &b.name))
    });
    sorted
}

/// The store's display name ('Steam', 'Epic Games') for a game source; `None` for 'manual' and 'rom'.
pub fn store_name_of(source: SourceId) -> Option<String> {
    let store = StoreSourceId::try_from(source).ok()?;
    STORE_PLATFORMS.get(&store).map(|p| p.name.clone())
}
