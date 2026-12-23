use indexmap::IndexMap;
use std::sync::LazyLock;

use crate::types::{Platform, PlatformKind, SourceId};

pub use crate::types::StoreSourceId;

fn platform(
    id: &str,
    name: &str,
    short_name: Option<&str>,
    kind: PlatformKind,
    icon: &str,
    sort_order: i64,
) -> Platform {
    Platform {
        id: id.to_string(),
        name: name.to_string(),
        short_name: short_name.map(str::to_string),
        kind,
        icon: icon.to_string(),
        sort_order,
        manufacturer: None,
        release_year: None,
    }
}

/// Platform rows for the store providers. `icon` is a simple-icons slug; `short_name` is the store name the
/// Library tab strip and the detail panel's platform pill show when the full name is long.
pub static STORE_PLATFORMS: LazyLock<IndexMap<StoreSourceId, Platform>> = LazyLock::new(|| {
    let store = PlatformKind::Store;
    IndexMap::from([
        (
            StoreSourceId::Steam,
            platform("steam", "Steam", None, store, "steam", 10),
        ),
        (
            StoreSourceId::Epic,
            platform("epic", "Epic Games", Some("Epic"), store, "epicgames", 20),
        ),
        (
            StoreSourceId::Gog,
            platform("gog", "GOG", None, store, "gogdotcom", 30),
        ),
        (
            StoreSourceId::Ea,
            platform("ea", "EA App", Some("EA"), store, "ea", 40),
        ),
        (
            StoreSourceId::Battlenet,
            platform("battlenet", "Battle.net", None, store, "battledotnet", 50),
        ),
        (
            StoreSourceId::Ubisoft,
            platform(
                "ubisoft",
                "Ubisoft Connect",
                Some("Ubisoft"),
                store,
                "ubisoft",
                60,
            ),
        ),
        // Not 'xbox': that is ES-DE's id for the emulated original Xbox (its ROM folder, its games' platform).
        (
            StoreSourceId::Xbox,
            platform("xbox-pc", "Xbox", None, store, "xbox", 70),
        ),
    ])
});

/// Platform row for user-added executables. `icon` is a lucide icon name.
pub static PC_PLATFORM: LazyLock<Platform> =
    LazyLock::new(|| platform("pc", "PC", None, PlatformKind::Pc, "monitor", 80));

/// Emulated systems sort after the stores; their sortOrder is 100 + position in systems.json.
pub const SYSTEM_SORT_BASE: i64 = 100;

pub fn platform_for_source(source: SourceId) -> Option<Platform> {
    let store = match source {
        SourceId::Manual => return Some(PC_PLATFORM.clone()),
        SourceId::Rom => return None,
        SourceId::Steam => StoreSourceId::Steam,
        SourceId::Epic => StoreSourceId::Epic,
        SourceId::Gog => StoreSourceId::Gog,
        SourceId::Ea => StoreSourceId::Ea,
        SourceId::Battlenet => StoreSourceId::Battlenet,
        SourceId::Ubisoft => StoreSourceId::Ubisoft,
        SourceId::Xbox => StoreSourceId::Xbox,
    };
    STORE_PLATFORMS.get(&store).cloned()
}
