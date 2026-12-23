//! Store accounts for the mock (docs/ARCHITECTURE.md §4.8 / §6.4): the account status per store and the owned, not
//! installed games each signed-in account "imports". Steam and GOG start signed in, so their owned games are in the
//! library from the first get_library(); Epic's arrive when the user signs in from the Library's Library Import
//! (Add Games).

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    AccountStatus, Game, GameMetadata, GameMetadataLinks, GameMetadataStatus, LaunchSpec,
    StoreSourceId, TrackingSpec, STORE_SOURCES,
};
use serde_json::{json, Value};

use super::art::{steam_art, steam_store_url};
use super::data::{build_game, days_ago, extra, strings, Seed};

/// The reason shown on the Ubisoft row (the same text the main process uses).
pub const UBISOFT_REASON: &str =
    "Ubisoft does not offer a sign-in that PlayOut can use; your owned games come from the Ubisoft Connect client.";

/// Persona names the fake sign-in reports per store.
pub static MOCK_DISPLAY_NAMES: LazyLock<IndexMap<StoreSourceId, &'static str>> =
    LazyLock::new(|| {
        IndexMap::from([
            (StoreSourceId::Steam, "example_user"),
            (StoreSourceId::Epic, "JeremyB"),
            (StoreSourceId::Gog, "jeremy.bristol"),
            (StoreSourceId::Ea, "JeremyB_EA"),
            (StoreSourceId::Battlenet, "Jeremy#1138"),
            (StoreSourceId::Ubisoft, "JeremyB"),
            (StoreSourceId::Xbox, "Jeremy B"),
        ])
    });

/// Fresh account statuses in STORE_SOURCES order: Steam and GOG signed in with a past import, the rest signed out.
pub fn mock_accounts() -> Vec<AccountStatus> {
    STORE_SOURCES
        .iter()
        .filter_map(|source| source.as_store())
        .map(|id| {
            let signed_out = AccountStatus {
                source: id,
                supported: true,
                reason: None,
                signed_in: false,
                display_name: None,
                last_import_at: None,
                last_import_count: None,
                importing: false,
                via_settings: None,
                error: None,
                error_kind: None,
            };
            let signed_in = |imported_days_ago: f64, count: i64| AccountStatus {
                signed_in: true,
                display_name: Some(MOCK_DISPLAY_NAMES[&id].into()),
                last_import_at: Some(days_ago(imported_days_ago)),
                last_import_count: Some(count),
                ..signed_out.clone()
            };
            match id {
                StoreSourceId::Steam => signed_in(0.6, 15),
                StoreSourceId::Gog => signed_in(2.1, 5),
                StoreSourceId::Ubisoft => AccountStatus {
                    supported: false,
                    reason: Some(UBISOFT_REASON.into()),
                    ..signed_out
                },
                _ => signed_out,
            }
        })
        .collect()
}

/// Accounts for the empty screen: nobody signed in.
pub fn signed_out_accounts() -> Vec<AccountStatus> {
    mock_accounts()
        .into_iter()
        .map(|a| AccountStatus {
            signed_in: false,
            display_name: None,
            last_import_at: None,
            last_import_count: None,
            ..a
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Owned, not installed games
// ---------------------------------------------------------------------------

struct OwnedSeed {
    source: StoreSourceId,
    external_id: &'static str,
    title: &'static str,
    /// Steam app id whose CDN art stands in for the store's own art.
    art: i64,
    /// Download size in bytes the fake install reports (Steam / Epic / GOG show bytes, Xbox does not).
    bytes: i64,
    store_playtime: Option<i64>,
    last_played: Option<f64>,
    added: f64,
    metadata: GameMetadata,
    extra: Option<IndexMap<String, Value>>,
}

const GB: f64 = 1_073_741_824.0;

/// PORT-NOTE: byte counts are whole numbers here (InstallProgress.bytesTotal is an i64); TS had 751619276.8 for
/// Terraria's 0.7 GB.
fn gb(size: f64) -> i64 {
    (size * GB).round() as i64
}

/// The store's install URI form for an owned game (docs/research/store-accounts.md §8).
pub fn install_uri(source: StoreSourceId, external_id: &str) -> String {
    match source {
        StoreSourceId::Steam => format!("steam://install/{external_id}"),
        StoreSourceId::Epic => {
            format!("com.epicgames.launcher://apps/{external_id}?action=install")
        }
        StoreSourceId::Gog => format!("goggalaxy://openGameView/{external_id}"),
        StoreSourceId::Ea => format!("origin2://game/launch/?offerIds={external_id}"),
        StoreSourceId::Battlenet => format!("battlenet://{external_id}"),
        StoreSourceId::Ubisoft => format!("uplay://install/{external_id}"),
        StoreSourceId::Xbox => format!("msxbox://game/?productId={external_id}"),
    }
}

/// The launch form the game gets once the fake install completes.
pub fn launch_uri(source: StoreSourceId, external_id: &str) -> String {
    match source {
        StoreSourceId::Steam => format!("steam://rungameid/{external_id}"),
        StoreSourceId::Epic => {
            format!("com.epicgames.launcher://apps/{external_id}?action=launch&silent=true")
        }
        StoreSourceId::Gog => format!("goggalaxy://runGameId/{external_id}"),
        StoreSourceId::Ea => format!("origin2://game/launch/?offerIds={external_id}"),
        StoreSourceId::Battlenet => format!("battlenet://{external_id}"),
        StoreSourceId::Ubisoft => format!("uplay://launch/{external_id}/0"),
        StoreSourceId::Xbox => format!("msxbox://game/?productId={external_id}"),
    }
}

static OWNED: LazyLock<Vec<OwnedSeed>> = LazyLock::new(|| {
    vec![
        OwnedSeed {
            source: StoreSourceId::Steam,
            external_id: "1174180",
            title: "Red Dead Redemption 2",
            art: 1174180,
            bytes: gb(116.0),
            store_playtime: Some(95),
            last_played: Some(410.0),
            added: 400.0,
            metadata: GameMetadata {
                short_description: Some(
                    "Arthur Morgan and the Van der Linde gang on the run across a dying \
                    American frontier."
                        .into(),
                ),
                release_date: Some("2019-12-05".into()),
                developers: Some(strings(&["Rockstar Games"])),
                publishers: Some(strings(&["Rockstar Games"])),
                genres: Some(strings(&["Action", "Adventure", "Open World"])),
                links: Some(GameMetadataLinks {
                    store: Some(steam_store_url(1174180)),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"steamAppId":1174180})),
        },
        OwnedSeed {
            source: StoreSourceId::Steam,
            external_id: "1817070",
            title: "Marvel's Spider-Man Remastered",
            art: 1817070,
            bytes: gb(75.0),
            store_playtime: None,
            last_played: None,
            added: 120.0,
            metadata: GameMetadata {
                short_description: Some(
                    "Swing through Marvel’s New York as an experienced Peter Parker in the \
                    PC remaster."
                        .into(),
                ),
                release_date: Some("2022-08-12".into()),
                developers: Some(strings(&["Insomniac Games", "Nixxes Software"])),
                publishers: Some(strings(&["PlayStation Publishing LLC"])),
                genres: Some(strings(&["Action", "Adventure"])),
                links: Some(GameMetadataLinks {
                    store: Some(steam_store_url(1817070)),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"steamAppId":1817070})),
        },
        OwnedSeed {
            source: StoreSourceId::Steam,
            external_id: "2050650",
            title: "Resident Evil 4",
            art: 2050650,
            bytes: gb(67.0),
            store_playtime: None,
            last_played: None,
            added: 45.0,
            metadata: GameMetadata {
                short_description: Some(
                    "The 2023 remake: Leon Kennedy in a Spanish village six years after \
                    Raccoon City."
                        .into(),
                ),
                release_date: Some("2023-03-23".into()),
                developers: Some(strings(&["CAPCOM Co., Ltd."])),
                publishers: Some(strings(&["CAPCOM Co., Ltd."])),
                genres: Some(strings(&["Action", "Horror", "Survival"])),
                links: Some(GameMetadataLinks {
                    store: Some(steam_store_url(2050650)),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"steamAppId":2050650})),
        },
        OwnedSeed {
            source: StoreSourceId::Epic,
            external_id: "Snapdragon",
            title: "Death Stranding Director's Cut",
            art: 1850570,
            bytes: gb(70.0),
            store_playtime: None,
            last_played: None,
            added: 300.0,
            metadata: GameMetadata {
                short_description: Some(
                    "Sam Porter Bridges reconnects a fractured America one delivery at a \
                    time."
                        .into(),
                ),
                release_date: Some("2022-03-30".into()),
                developers: Some(strings(&["Kojima Productions"])),
                publishers: Some(strings(&["505 Games"])),
                genres: Some(strings(&["Action", "Adventure", "Open World"])),
                links: Some(GameMetadataLinks {
                    store: Some(
                        "https://store.epicgames.com/en-US/p/death-stranding-directors-cut".into(),
                    ),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"epicAppName":"Snapdragon","epicNamespace":"snapdragon"})),
        },
        OwnedSeed {
            source: StoreSourceId::Epic,
            external_id: "Kena",
            title: "Kena: Bridge of Spirits",
            art: 1954200,
            bytes: gb(25.0),
            store_playtime: None,
            last_played: None,
            added: 260.0,
            metadata: GameMetadata {
                short_description: Some(
                    "A young spirit guide and her Rot companions restore a forgotten \
                    village."
                        .into(),
                ),
                release_date: Some("2021-09-21".into()),
                developers: Some(strings(&["Ember Lab"])),
                publishers: Some(strings(&["Ember Lab"])),
                genres: Some(strings(&["Action", "Adventure"])),
                links: Some(GameMetadataLinks {
                    store: Some(
                        "https://store.epicgames.com/en-US/p/kena-bridge-of-spirits".into(),
                    ),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"epicAppName":"Kena","epicNamespace":"kena"})),
        },
        OwnedSeed {
            source: StoreSourceId::Epic,
            external_id: "Phoenix",
            title: "Hogwarts Legacy",
            art: 990080,
            bytes: gb(85.0),
            store_playtime: None,
            last_played: None,
            added: 200.0,
            metadata: GameMetadata {
                short_description: Some(
                    "An open-world RPG set in the 1800s wizarding world.".into(),
                ),
                release_date: Some("2023-02-10".into()),
                developers: Some(strings(&["Avalanche Software"])),
                publishers: Some(strings(&["Warner Bros. Games"])),
                genres: Some(strings(&["RPG", "Adventure", "Open World"])),
                links: Some(GameMetadataLinks {
                    store: Some("https://store.epicgames.com/en-US/p/hogwarts-legacy".into()),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"epicAppName":"Phoenix","epicNamespace":"phoenix"})),
        },
        OwnedSeed {
            source: StoreSourceId::Gog,
            external_id: "1207665503",
            title: "Terraria",
            art: 105600,
            bytes: gb(0.7),
            store_playtime: Some(1260),
            last_played: Some(600.0),
            added: 900.0,
            metadata: GameMetadata {
                short_description: Some(
                    "Dig, fight, explore and build in a procedurally generated 2D world.".into(),
                ),
                release_date: Some("2011-05-16".into()),
                developers: Some(strings(&["Re-Logic"])),
                publishers: Some(strings(&["Re-Logic"])),
                genres: Some(strings(&["Sandbox", "Adventure", "Survival"])),
                links: Some(GameMetadataLinks {
                    store: Some("https://www.gog.com/game/terraria".into()),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"gogProductId":1207665503})),
        },
        OwnedSeed {
            source: StoreSourceId::Gog,
            external_id: "1506604264",
            title: "Horizon Zero Dawn Complete Edition",
            art: 1151640,
            bytes: gb(68.0),
            store_playtime: None,
            last_played: None,
            added: 150.0,
            metadata: GameMetadata {
                short_description: Some(
                    "Aloy hunts machine beasts across a lush post-apocalyptic Earth; \
                    includes The Frozen Wilds."
                        .into(),
                ),
                release_date: Some("2020-08-07".into()),
                developers: Some(strings(&["Guerrilla"])),
                publishers: Some(strings(&["PlayStation Publishing LLC"])),
                genres: Some(strings(&["Action", "RPG", "Open World"])),
                links: Some(GameMetadataLinks {
                    store: Some(
                        "https://www.gog.com/game/horizon_zero_dawn_complete_edition".into(),
                    ),
                    website: None,
                }),
                ..Default::default()
            },
            extra: extra(json!({"gogProductId":1506604264})),
        },
    ]
});

/// Download size in bytes the fake install of an owned game reports, by game id (None = indeterminate).
pub fn owned_game_bytes(game_id: &str) -> Option<i64> {
    OWNED
        .iter()
        .find(|o| format!("{}:{}", o.source, o.external_id) == game_id)
        .filter(|seed| seed.source != StoreSourceId::Xbox)
        .map(|seed| seed.bytes)
}

/// Fresh Game records of the games `source`'s account owns but has not installed: `installed: false, owned: true`, no
/// install dir, `launch` set to the store's install URI form and `tracking: { mode: 'none' }` (the shape
/// `LibraryService.merge_owned` creates), with the store's art already imported.
pub fn owned_games(source: StoreSourceId) -> Vec<Game> {
    OWNED
        .iter()
        .filter(|o| o.source == source)
        .map(|o| {
            let mut game = build_game(Seed {
                source: o.source.into(),
                external_id: o.external_id.into(),
                platform_id: STORE_PLATFORMS[&o.source].id.clone(),
                title: o.title.into(),
                installed: Some(false),
                launch: LaunchSpec::Uri {
                    uri: install_uri(o.source, o.external_id),
                },
                tracking: TrackingSpec::None,
                playtime: 0,
                store_playtime: o.store_playtime,
                last_played: o.last_played,
                play_count: 0,
                added: o.added,
                metadata: GameMetadata {
                    updated_at: Some(days_ago(3.0)),
                    ..o.metadata.clone()
                },
                media: steam_art(o.art, None),
                metadata_status: Some(GameMetadataStatus::Done),
                extra: o.extra.clone(),
                ..Default::default()
            });
            game.owned = Some(true);
            game
        })
        .collect()
}

/// Install folder the fake install "creates" for an owned game.
pub fn install_dir_for(source: StoreSourceId, title: &str) -> String {
    let folder = title.replace([':', '\'', '"', '?', '*', '<', '>', '|'], "");
    let folder = folder.trim();
    match source {
        StoreSourceId::Steam => {
            format!("C:\\Program Files (x86)\\Steam\\steamapps\\common\\{folder}")
        }
        StoreSourceId::Epic => format!("C:\\Program Files\\Epic Games\\{folder}"),
        StoreSourceId::Gog => format!("C:\\Program Files (x86)\\GOG Galaxy\\Games\\{folder}"),
        StoreSourceId::Ea => format!("C:\\Program Files\\EA Games\\{folder}"),
        StoreSourceId::Battlenet => format!("C:\\Program Files (x86)\\{folder}"),
        StoreSourceId::Ubisoft => {
            format!("C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\{folder}")
        }
        StoreSourceId::Xbox => format!("C:\\XboxGames\\{folder}\\Content"),
    }
}
