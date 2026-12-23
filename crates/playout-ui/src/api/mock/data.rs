//! The sample library behind the mock API: games across every source PlayOut supports, with real Steam CDN art and
//! realistic metadata. Everything is relative to MOCK_BASE_DATE so screenshots are reproducible.

use std::sync::LazyLock;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexMap;
use playout_shared::metadata_edit::{with_metadata_edit, MetadataEdit};
use playout_shared::platforms::{PC_PLATFORM, STORE_PLATFORMS};
use playout_shared::types::{
    ClientInfo, DifficultyLevel, Game, GameMedia, GameMetadata, GameMetadataAchievements,
    GameMetadataCurrentPlayers, GameMetadataHltb, GameMetadataLaunchboxGenres, GameMetadataLinks,
    GameMetadataLocalPlayers, GameMetadataPeakPlayers, GameMetadataReviewScore,
    GameMetadataReviewScoreSource, GameMetadataStatus, GameMetadataSteamTags, GameUserData,
    LaunchOption, LaunchOptionSource, LaunchSpec, Platform, SourceId, SteamControls,
    SteamControlsController, SteamControlsKeyboard, SteamControlsTouch, StoreSourceId,
    TrackingSpec,
};
use regex::Regex;
use serde_json::{json, Value};

use super::art::{steam_art, steam_store_url};
use super::systems::system_platforms;
use crate::lib::platforms::locale_compare;

/// Fixed "now" for the sample data (play dates, metadata timestamps); the live clock is only used for new events.
pub const MOCK_BASE_DATE: &str = "2026-10-28T19:30:00.000Z";
static BASE_MS: LazyLock<i64> = LazyLock::new(|| {
    DateTime::parse_from_rfc3339(MOCK_BASE_DATE)
        .expect("MOCK_BASE_DATE is a valid date")
        .timestamp_millis()
});

/// ISO timestamp `days` days (fractions allowed) before the base date.
pub fn days_ago(days: f64) -> String {
    // JS Math.round: halves go up.
    let back = (days * 86_400_000.0 + 0.5).floor() as i64;
    DateTime::from_timestamp_millis(*BASE_MS - back)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

static LEADING_ARTICLE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?i:the|a|an)\s+"));
static NOT_LETTER_DIGIT_SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"[^\p{L}\p{N}\s]"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));

/// Mirror of the core's util text sort_title (the UI does not depend on the core).
pub fn sort_title(title: &str) -> String {
    let lower = title.to_lowercase();
    let no_article = LEADING_ARTICLE.replace(&lower, "");
    let no_punctuation = NOT_LETTER_DIGIT_SPACE.replace_all(&no_article, " ");
    SPACES.replace_all(&no_punctuation, " ").trim().to_string()
}

/// The mock's own Emulation folder (Settings › Library › Emulation Folder on Default), in its settings folder as
/// the core's is.
pub const MOCK_EMULATION_DIR: &str = "C:\\Users\\Player\\AppData\\Roaming\\PlayOut\\Emulation";
/// The ROM folder: as in the core, the Emulation folder's (MOCK_EMULATION_DIR) roms folder, so the seeded ROM games
/// are in it.
pub const ROMS_ROOT: &str = "C:\\Users\\Player\\AppData\\Roaming\\PlayOut\\Emulation\\roms";
pub const ESDE_HOME: &str = "C:\\Users\\Player\\ES-DE";

/// Metroid Dread needs Ryujinx, which the mock machine does not have: launching it yields the emulator-missing error.
pub const EMULATOR_MISSING_GAME_ID: &str = "rom:switch:J0ObT-tclQ1dxnSu";

pub static SOURCE_NAMES: LazyLock<IndexMap<SourceId, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        (SourceId::Steam, "Steam"),
        (SourceId::Epic, "Epic Games"),
        (SourceId::Gog, "GOG"),
        (SourceId::Ea, "EA App"),
        (SourceId::Battlenet, "Battle.net"),
        (SourceId::Ubisoft, "Ubisoft Connect"),
        (SourceId::Xbox, "Xbox"),
        (SourceId::Manual, "PC games"),
        (SourceId::Rom, "ROMs"),
    ])
});

fn client(path: &str, version: Option<&str>) -> ClientInfo {
    ClientInfo {
        installed: true,
        path: Some(path.into()),
        version: version.map(Into::into),
    }
}

/// A source that needs no client (`installed`), or whose client is not there.
fn no_path(installed: bool) -> ClientInfo {
    ClientInfo {
        installed,
        ..Default::default()
    }
}

/// Store clients found on the mock machine. Ubisoft Connect was uninstalled, which is why its game is marked not
/// installed.
pub static DETECTED_CLIENTS: LazyLock<IndexMap<SourceId, ClientInfo>> = LazyLock::new(|| {
    IndexMap::from([
        (
            SourceId::Steam,
            client("C:\\Program Files (x86)\\Steam\\steam.exe", None),
        ),
        (
            SourceId::Epic,
            client(
                "C:\\Program Files (x86)\\Epic Games\\Launcher\\Portal\\Binaries\\Win64\\\
                 EpicGamesLauncher.exe",
                Some("18.6.0"),
            ),
        ),
        (
            SourceId::Gog,
            client(
                "C:\\Program Files (x86)\\GOG Galaxy\\GalaxyClient.exe",
                Some("2.0.80"),
            ),
        ),
        (
            SourceId::Ea,
            client(
                "C:\\Program Files\\Electronic Arts\\EA Desktop\\EA Desktop\\EADesktop.exe",
                Some("13.428.0.5"),
            ),
        ),
        (
            SourceId::Battlenet,
            client(
                "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe",
                Some("2.42.0"),
            ),
        ),
        (SourceId::Ubisoft, no_path(false)),
        (
            SourceId::Xbox,
            client(
                "C:\\Program Files\\WindowsApps\\\
                 Microsoft.GamingApp_2510.1001.6.0_x64__8wekyb3d8bbwe",
                Some("2510.1001.6.0"),
            ),
        ),
        (SourceId::Manual, no_path(true)),
        (SourceId::Rom, no_path(true)),
    ])
});

/// No store client at all: the `screen=empty` state.
pub static NO_CLIENTS: LazyLock<IndexMap<SourceId, ClientInfo>> = LazyLock::new(|| {
    SourceId::ALL
        .iter()
        .map(|id| (*id, no_path(!id.is_store())))
        .collect()
});

// ---------------------------------------------------------------------------
// Seed helpers
// ---------------------------------------------------------------------------

pub(super) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// `Game.extra` from an object literal.
pub(super) fn extra(value: Value) -> Option<IndexMap<String, Value>> {
    match value {
        Value::Object(map) => Some(map.into_iter().collect()),
        _ => None,
    }
}

fn sources(entries: &[(&str, &str)]) -> Option<IndexMap<String, String>> {
    Some(
        entries
            .iter()
            .map(|(name, id)| (name.to_string(), id.to_string()))
            .collect(),
    )
}

#[derive(Debug, Clone, Default)]
struct MetaInput {
    desc: &'static str,
    short: &'static str,
    released: &'static str,
    dev: &'static [&'static str],
    /// `pub` in TS (a Rust keyword).
    publ: &'static [&'static str],
    genres: &'static [&'static str],
    /// LaunchBox genres (shown instead of `genres` for a ROM game).
    lb: Option<&'static [&'static str]>,
    tags: Option<&'static [&'static str]>,
    rating: Option<f64>,
    players: Option<&'static str>,
    /// HowLongToBeat hours: main, main + extras, completionist.
    hltb: Option<[f64; 3]>,
    /// unlocked, total
    ach: Option<[i64; 2]>,
    current_players: Option<i64>,
    /// All-time peak (SteamCharts); 0 = not tracked there.
    peak_players: Option<i64>,
    store: Option<String>,
    website: Option<&'static str>,
    sources: Option<IndexMap<String, String>>,
}

/// `Number.parseInt(text, 10)` for the player ranges: the leading digits, None without any.
fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

fn meta(m: MetaInput) -> GameMetadata {
    let mut result = GameMetadata {
        description: Some(m.desc.into()),
        short_description: Some(m.short.into()),
        release_date: Some(m.released.into()),
        developers: Some(strings(m.dev)),
        publishers: Some(strings(m.publ)),
        genres: Some(strings(m.genres)),
        updated_at: Some(days_ago(3.0)),
        ..Default::default()
    };
    if let Some(lb) = m.lb {
        result.launchbox_genres = Some(GameMetadataLaunchboxGenres {
            genres: Some(strings(lb)),
            launchbox_id: Some(2),
            updated_at: Some(days_ago(3.0)),
            missed_at: None,
        });
    }
    if let Some(tags) = m.tags {
        result.tags = Some(strings(tags));
        let has = |genre: &str| m.genres.contains(&genre);
        // Steam's player tags: the mock's tags after the genres (Steam lists genres among its tags too).
        result.steam_tags = Some(GameMetadataSteamTags {
            tags: strings(&[m.genres, tags].concat()),
            updated_at: Some(days_ago(3.0)),
            // Steam's controller support (the game page's controls badge): the action games play with a pad, the
            // action shooters fully with mouse and keyboard too (Full Controller Support + Mouse & Keyboard), the
            // card games by touch.
            controls: Some(SteamControls {
                controller: has("Action").then_some(SteamControlsController::Full),
                vr: None,
                keyboard: (has("Action") && has("Shooter")).then_some(SteamControlsKeyboard::Full),
                touch: has("Card Game").then_some(SteamControlsTouch::Supported),
                lightgun: None,
            }),
            // Steam Workshop (the game page's Workshop link): the card games have none, so their square is empty.
            // The metroidvanias were read before the Workshop flag (not known): their page asks the mock, and the
            // square appears.
            workshop: (!has("Metroidvania")).then(|| !has("Card Game")),
            ..Default::default()
        });
    }
    if let Some(rating) = m.rating {
        result.rating = Some(rating);
        // An IGDB user rating near the rating.
        result.review_score = Some(GameMetadataReviewScore {
            source: Some(GameMetadataReviewScoreSource::Steam),
            score: Some((rating + 0.5).floor()),
            count: Some(2400),
            label: Some("Very Positive".into()),
            steam_app_id: Some(1),
            updated_at: Some(days_ago(3.0)),
            ..Default::default()
        });
    }
    if let Some(players) = m.players.filter(|players| !players.is_empty()) {
        result.players = Some(players.into());
        // LaunchBox's MaxPlayers: the top of the mock's range ("1-4" -> 4).
        let max = players.rsplit('-').next().and_then(parse_int).unwrap_or(0);
        if max > 0 {
            result.local_players = Some(GameMetadataLocalPlayers {
                max: Some(max),
                launchbox_id: Some(1),
                updated_at: Some(days_ago(3.0)),
                ..Default::default()
            });
        }
    }
    if let Some([main, more, completionist]) = m.hltb {
        result.hltb = Some(GameMetadataHltb {
            main: Some(main),
            extra: Some(more),
            completionist: Some(completionist),
            updated_at: Some(days_ago(3.0)),
            ..Default::default()
        });
    }
    if let Some([unlocked, total]) = m.ach {
        result.achievements = Some(GameMetadataAchievements {
            unlocked,
            total,
            updated_at: days_ago(0.1),
        });
    }
    if let Some(count) = m.current_players {
        result.current_players = Some(GameMetadataCurrentPlayers {
            count,
            updated_at: MOCK_BASE_DATE.into(),
        });
    }
    if let Some(count) = m.peak_players {
        result.peak_players = Some(GameMetadataPeakPlayers {
            count,
            updated_at: MOCK_BASE_DATE.into(),
        });
    }
    if m.store.is_some() || m.website.is_some() {
        result.links = Some(GameMetadataLinks {
            store: m.store,
            website: m.website.map(Into::into),
        });
    }
    if m.sources.is_some() {
        result.sources = m.sources;
    }
    result
}

/// What [`build_game`] makes a game from.
// PORT-NOTE: public because the other mock files build games from it too (in TS they passed object literals).
#[derive(Debug, Clone)]
pub struct Seed {
    /// Explicit id for ROM games (`rom:${systemId}:${hash}`); store games derive `${source}:${externalId}`.
    pub id: Option<String>,
    pub source: SourceId,
    pub external_id: String,
    pub platform_id: String,
    pub title: String,
    pub launch: LaunchSpec,
    pub tracking: TrackingSpec,
    pub install_dir: Option<String>,
    pub exe_path: Option<String>,
    pub rom_path: Option<String>,
    pub installed: Option<bool>,
    pub hidden: Option<bool>,
    pub favorite: Option<bool>,
    /// Minutes tracked by PlayOut.
    pub playtime: i64,
    pub store_playtime: Option<i64>,
    /// Days before the base date; None = never played.
    pub last_played: Option<f64>,
    pub play_count: i64,
    /// Days before the base date.
    pub added: f64,
    pub metadata: GameMetadata,
    pub media: GameMedia,
    pub metadata_status: Option<GameMetadataStatus>,
    pub user: Option<GameUserData>,
    pub extra: Option<IndexMap<String, Value>>,
    pub launch_options: Option<Vec<LaunchOption>>,
    pub launch_name: Option<String>,
}

impl Default for Seed {
    /// The optional fields absent, for `..Default::default()`. The required ones are placeholders to be set.
    fn default() -> Self {
        Self {
            id: None,
            source: SourceId::Manual,
            external_id: String::new(),
            platform_id: String::new(),
            title: String::new(),
            launch: LaunchSpec::Uri { uri: String::new() },
            tracking: TrackingSpec::None,
            install_dir: None,
            exe_path: None,
            rom_path: None,
            installed: None,
            hidden: None,
            favorite: None,
            playtime: 0,
            store_playtime: None,
            last_played: None,
            play_count: 0,
            added: 0.0,
            metadata: GameMetadata::default(),
            media: GameMedia::default(),
            metadata_status: None,
            user: None,
            extra: None,
            launch_options: None,
            launch_name: None,
        }
    }
}

/// The user's Difficulty picks (the Edit sheet's, saved as `user.metadataEdits.difficulty` like any edit) for some
/// sample games, so Filters > Difficulty has every level. The rest have no pick, so they are Medium (no Medium picks:
/// the default covers it, and a game without a local edit is what the edit tests start from).
// Hollow Knight has no pick: its Souls-like tag makes it Hard. Elden Ring's pick beats its Souls-like tag.
const MOCK_DIFFICULTY: &[(&str, DifficultyLevel)] = &[
    ("Stardew Valley", DifficultyLevel::Story),
    ("Disco Elysium: The Final Cut", DifficultyLevel::Story),
    ("It Takes Two", DifficultyLevel::Easy),
    ("Portal 2", DifficultyLevel::Easy),
    ("Forza Horizon 5", DifficultyLevel::Easy),
    ("Slay the Spire", DifficultyLevel::Hard),
    ("Dead Cells", DifficultyLevel::Hard),
    ("Celeste", DifficultyLevel::Impossible),
    ("Elden Ring", DifficultyLevel::Impossible),
    ("Metal Slug", DifficultyLevel::Impossible),
];

/// Review scores for some sample games below the 80s and 90s most have, so every band of Filters > Reviews has a game
/// (the mock's scores otherwise follow its ratings).
const MOCK_REVIEW_SCORES: &[(&str, f64)] = &[
    ("Destroy All Humans!", 64.0),
    ("Diablo IV", 52.0),
    ("Helldivers 2", 72.0),
    ("Overwatch 2", 24.0),
];

fn by_title<T: Copy>(table: &[(&str, T)], title: &str) -> Option<T> {
    table
        .iter()
        .find(|(name, _)| *name == title)
        .map(|(_, value)| *value)
}

pub fn build_game(seed: Seed) -> Game {
    let not_empty = |text: Option<String>| text.filter(|text| !text.is_empty());
    let mut game = Game {
        id: seed
            .id
            .unwrap_or_else(|| format!("{}:{}", seed.source, seed.external_id)),
        source: seed.source,
        external_id: seed.external_id,
        platform_id: seed.platform_id,
        sort_title: sort_title(&seed.title),
        title: seed.title,
        installed: seed.installed.unwrap_or(true),
        owned: None,
        install_dir: not_empty(seed.install_dir),
        exe_path: not_empty(seed.exe_path),
        rom_path: not_empty(seed.rom_path),
        rom_removed: None,
        launch: seed.launch,
        tracking: seed.tracking,
        launch_options: seed.launch_options,
        launch_name: not_empty(seed.launch_name),
        hidden: seed.hidden.unwrap_or(false),
        hidden_by_store: None,
        favorite: seed.favorite.unwrap_or(false),
        favorite_at: None,
        completed: None,
        playtime_minutes: seed.playtime,
        store_playtime_minutes: seed.store_playtime,
        last_played: seed.last_played.map(days_ago),
        play_count: seed.play_count,
        added_at: days_ago(seed.added),
        metadata: seed.metadata,
        media: seed.media,
        metadata_status: seed.metadata_status.unwrap_or(GameMetadataStatus::Done),
        user: seed.user.unwrap_or_default(),
        extra: seed.extra,
        remote: None,
        install_size: None,
        unknown: Default::default(),
    };
    if let Some(review) = by_title(MOCK_REVIEW_SCORES, &game.title) {
        if let Some(score) = game.metadata.review_score.as_mut() {
            score.score = Some(review);
        }
    }
    // ROM games show Game Mag Ratings' Final Score (period magazine reviews) instead.
    let scored = game.metadata.review_score.as_ref().and_then(|r| r.score);
    if let (SourceId::Rom, Some(score)) = (game.source, scored) {
        game.metadata.review_score = Some(GameMetadataReviewScore {
            source: Some(GameMetadataReviewScoreSource::Gmr),
            score: Some(score),
            count: Some(18),
            gmr_uvl_id: Some(6783),
            gmr_at: Some(days_ago(3.0)),
            updated_at: Some(days_ago(3.0)),
            ..Default::default()
        });
    }
    if let Some(level) = by_title(MOCK_DIFFICULTY, &game.title) {
        let picked = game.user.metadata_edits.as_ref().and_then(|e| e.difficulty);
        if picked.is_none() {
            let edit = MetadataEdit {
                difficulty: Some(level.into()),
                ..Default::default()
            };
            game.user = with_metadata_edit(&game.user, &edit);
        }
    }
    game
}

const STEAM_COMMON: &str = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\";

#[derive(Default)]
struct SteamSeed {
    app_id: i64,
    title: &'static str,
    folder: &'static str,
    playtime: i64,
    store_playtime: i64,
    last_played: Option<f64>,
    play_count: i64,
    added: f64,
    favorite: Option<bool>,
    hidden: Option<bool>,
    installed: Option<bool>,
    /// Without `store` and `sources`: [`steam`] fills them in.
    meta: MetaInput,
    // PORT-NOTE: `meta.sgdb` and `meta.hltbId` in TS.
    sgdb: &'static str,
    hltb_id: &'static str,
    screenshots: &'static [&'static str],
}

fn steam(s: SteamSeed) -> Seed {
    let install_dir = format!("{STEAM_COMMON}{}", s.folder);
    let app_id = s.app_id.to_string();
    Seed {
        source: SourceId::Steam,
        external_id: app_id.clone(),
        platform_id: "steam".into(),
        title: s.title.into(),
        install_dir: Some(install_dir.clone()),
        launch: LaunchSpec::Uri {
            uri: format!("steam://rungameid/{app_id}"),
        },
        tracking: TrackingSpec::InstallDir { install_dir },
        playtime: s.playtime,
        store_playtime: Some(s.store_playtime),
        last_played: s.last_played,
        play_count: s.play_count,
        added: s.added,
        favorite: s.favorite,
        hidden: s.hidden,
        installed: s.installed,
        metadata: meta(MetaInput {
            store: Some(steam_store_url(s.app_id)),
            sources: sources(&[
                ("steam", &app_id),
                ("steamgriddb", s.sgdb),
                ("hltb", s.hltb_id),
            ]),
            ..s.meta
        }),
        media: steam_art(s.app_id, Some(s.screenshots)),
        extra: extra(json!({ "appid": s.app_id })),
        ..Default::default()
    }
}

#[derive(Default)]
struct RomSeed {
    hash: &'static str,
    system_id: &'static str,
    /// Path relative to the ROM root, forward slashes (this is `external_id`).
    relative_path: &'static str,
    title: &'static str,
    tags: &'static [&'static str],
    playtime: i64,
    last_played: Option<f64>,
    play_count: i64,
    favorite: Option<bool>,
    meta: MetaInput,
    media: GameMedia,
}

fn rom(r: RomSeed) -> Seed {
    let rom_path = format!("{ROMS_ROOT}\\{}", r.relative_path.replace('/', "\\"));
    Seed {
        // Same scheme as the core's util ids make_game_id: first 16 chars of the base64url SHA-1 of the relative
        // path.
        id: Some(format!("rom:{}:{}", r.system_id, r.hash)),
        source: SourceId::Rom,
        external_id: r.relative_path.into(),
        platform_id: r.system_id.into(),
        title: r.title.into(),
        rom_path: Some(rom_path.clone()),
        launch: LaunchSpec::Emulator {
            system_id: r.system_id.into(),
            rom_path,
            emulator_id: None,
        },
        tracking: TrackingSpec::Spawned,
        playtime: r.playtime,
        last_played: r.last_played,
        play_count: r.play_count,
        added: 90.0,
        favorite: r.favorite,
        metadata: meta(r.meta),
        media: r.media,
        extra: if r.tags.is_empty() {
            None
        } else {
            extra(json!({ "tags": r.tags.join(", ") }))
        },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// The catalogue
// ---------------------------------------------------------------------------

static STEAM_GAMES: LazyLock<Vec<Seed>> = LazyLock::new(|| {
    vec![
        steam(SteamSeed {
            app_id: 1145360,
            title: "Hades",
            folder: "Hades",
            playtime: 1240,
            store_playtime: 3180,
            last_played: Some(0.4),
            play_count: 38,
            added: 180.0,
            favorite: Some(true),
            meta: MetaInput {
                desc: "Defy the god of the dead as Zagreus, the immortal prince of the \
                    Underworld, and fight your way out of a realm that rearranges itself \
                    every time you die. Each escape attempt weaves Olympian boons into a \
                    new build, and every death sends you home to a cast that remembers \
                    what you did.",
                short: "Rogue-like dungeon crawler where every failed escape tells more of \
                    the story.",
                released: "2020-09-17",
                dev: &["Supergiant Games"],
                publ: &["Supergiant Games"],
                genres: &["Action", "Roguelike", "RPG"],
                tags: Some(&["Indie", "Hack and Slash", "Mythology"]),
                rating: Some(93.0),
                players: Some("1"),
                hltb: Some([22.5, 47.5, 96.0]),
                ach: Some([31, 49]),
                current_players: Some(2_957),
                peak_players: Some(37_209),
                website: Some("https://www.supergiantgames.com/games/hades/"),
                ..Default::default()
            },
            sgdb: "5248",
            hltb_id: "72276",
            screenshots: &[
                "c0fed447426b69981cf1721756acf75369801b31",
                "8a9f0953e8a014bd3df2789c2835cb787cd3764d",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 620,
            title: "Portal 2",
            folder: "Portal 2",
            playtime: 310,
            store_playtime: 1108,
            last_played: Some(15.0),
            play_count: 9,
            added: 400.0,
            meta: MetaInput {
                desc: "Return to Aperture Science long after the first game, with a portal \
                    gun, a sardonic AI and a crumbling facility to think your way \
                    through. The co-op campaign puts two players, and two sets of \
                    portals, into test chambers built for teamwork.",
                short: "Puzzle-platformer sequel with a full story campaign and two-player \
                    co-op.",
                released: "2011-04-18",
                dev: &["Valve"],
                publ: &["Valve"],
                genres: &["Puzzle", "Adventure", "Action"],
                tags: Some(&["First-Person", "Co-op", "Comedy"]),
                rating: Some(95.0),
                players: Some("1-2"),
                hltb: Some([8.5, 12.5, 20.5]),
                ach: Some([44, 51]),
                current_players: Some(1_755),
                peak_players: Some(587_150),
                website: Some("http://www.thinkwithportals.com/"),
                ..Default::default()
            },
            sgdb: "5240",
            hltb_id: "7231",
            screenshots: &[
                "f3f6787d74739d3b2ec8a484b5c994b3d31ef325",
                "6a4f5afdaa98402de9cf0b59fed27bab3256a6f4",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 367520,
            title: "Hollow Knight",
            folder: "Hollow Knight",
            playtime: 2050,
            store_playtime: 2740,
            last_played: Some(11.0),
            play_count: 27,
            added: 520.0,
            meta: MetaInput {
                desc: "Descend into Hallownest, a vast hand-drawn kingdom of insects and \
                    ruins, as a silent knight armed with a nail. Explore interlocking \
                    caverns, collect charms that reshape your abilities and uncover the \
                    sealed history of the kingdom at your own pace.",
                short: "Hand-drawn Metroidvania set in a fallen kingdom of insects.",
                released: "2017-02-24",
                dev: &["Team Cherry"],
                publ: &["Team Cherry"],
                genres: &["Metroidvania", "Action", "Adventure"],
                tags: Some(&["Indie", "Souls-like", "Atmospheric"]),
                rating: Some(87.0),
                players: Some("1"),
                hltb: Some([27.0, 41.0, 63.0]),
                ach: Some([29, 63]),
                current_players: Some(6_204),
                peak_players: Some(458_709),
                website: Some("http://hollowknight.com"),
                ..Default::default()
            },
            sgdb: "5237",
            hltb_id: "26286",
            screenshots: &[
                "5384f9f8b96a0b9934b2bc35a4058376211636d2",
                "d5b6edd94e77ba6db31c44d8a3c09d807ab27751",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 504230,
            title: "Celeste",
            folder: "Celeste",
            playtime: 640,
            store_playtime: 910,
            last_played: Some(7.0),
            play_count: 21,
            added: 600.0,
            meta: MetaInput {
                desc: "Help Madeline climb Celeste Mountain in a precise but forgiving \
                    platformer where every screen is a self-contained puzzle of dashes \
                    and wall-jumps. Assist mode lets you tune the challenge, and the \
                    B-sides are waiting when you want more.",
                short: "Tight pixel-art platformer about climbing a mountain and facing \
                    yourself.",
                released: "2018-01-25",
                dev: &["Maddy Makes Games", "Extremely OK Games"],
                publ: &["Maddy Makes Games"],
                genres: &["Platformer", "Action", "Adventure"],
                tags: Some(&["Indie", "Pixel Graphics", "Difficult"]),
                rating: Some(88.0),
                players: Some("1"),
                hltb: Some([8.0, 12.5, 39.0]),
                ach: Some([18, 32]),
                current_players: Some(1_874),
                peak_players: Some(31_470),
                website: Some("http://www.celestegame.com"),
                ..Default::default()
            },
            sgdb: "5233",
            hltb_id: "42826",
            screenshots: &[
                "1ad297c2044cdcf450ee83e56350cafb590da755",
                "03bfe6bd5ddac7f747c8d2aa1a4f82cfd53c6dcb",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 413150,
            title: "Stardew Valley",
            folder: "Stardew Valley",
            playtime: 4820,
            store_playtime: 9620,
            last_played: Some(3.0),
            play_count: 94,
            added: 900.0,
            favorite: Some(true),
            meta: MetaInput {
                desc: "Inherit your grandfather's run-down farm and build a new life in \
                    Pelican Town: grow crops, raise animals, fish, mine, befriend the \
                    villagers and maybe start a family. The seasons turn, the valley \
                    grows with you, and up to eight players can farm together.",
                short: "Open-ended farming and life sim in a small town with a lot of heart.",
                released: "2016-02-26",
                dev: &["ConcernedApe"],
                publ: &["ConcernedApe"],
                genres: &["Simulation", "RPG", "Farming"],
                tags: Some(&["Indie", "Relaxing", "Co-op"]),
                rating: Some(89.0),
                players: Some("1-8"),
                hltb: Some([53.0, 97.0, 159.0]),
                ach: Some([22, 49]),
                current_players: Some(37_901),
                peak_players: Some(875_343),
                website: Some("http://www.stardewvalley.net"),
                ..Default::default()
            },
            sgdb: "5218",
            hltb_id: "22615",
            screenshots: &[
                "b887651a93b0525739049eb4194f633de2df75be",
                "9ac899fe2cda15d48b0549bba77ef8c4a090a71c",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 1245620,
            title: "Elden Ring",
            folder: "ELDEN RING",
            playtime: 3900,
            store_playtime: 6150,
            last_played: Some(2.0),
            play_count: 41,
            added: 300.0,
            favorite: Some(true),
            meta: MetaInput {
                desc: "Rise, Tarnished, and travel the Lands Between in FromSoftware's \
                    open-world take on its demanding action RPG formula. Ride between \
                    ruined castles and golden fields, pick your battles, and claim the \
                    shattered Elden Ring from demigods who will not hand it over.",
                short: "Open-world action RPG with punishing bosses and the freedom to go \
                    anywhere.",
                released: "2022-02-25",
                dev: &["FromSoftware"],
                publ: &["FromSoftware", "Bandai Namco Entertainment"],
                genres: &["Action", "RPG", "Open World"],
                tags: Some(&["Souls-like", "Dark Fantasy", "Co-op"]),
                rating: Some(94.0),
                players: Some("1-4"),
                hltb: Some([60.0, 104.0, 135.0]),
                ach: Some([17, 42]),
                current_players: Some(20_841),
                peak_players: Some(953_426),
                website: Some("https://en.bandainamcoent.eu/elden-ring/elden-ring"),
                ..Default::default()
            },
            sgdb: "5247094",
            hltb_id: "68151",
            screenshots: &[
                "943bf6fe62352757d9070c1d33e50b92fe8539f1",
                "dcdac9e4b26ac0ee5248bfd2967d764fd00cdb42",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 1091500,
            title: "Cyberpunk 2077",
            folder: "Cyberpunk 2077",
            playtime: 2610,
            store_playtime: 4330,
            last_played: Some(6.0),
            play_count: 33,
            added: 450.0,
            meta: MetaInput {
                desc: "Become V, a mercenary in Night City, a megalopolis obsessed with \
                    power, glamour and body modification. Build your character around \
                    netrunning, blades or guns, and shape the story of a city that chews \
                    people up through the choices you make.",
                short: "First-person open-world RPG set in the neon sprawl of Night City.",
                released: "2020-12-10",
                dev: &["CD PROJEKT RED"],
                publ: &["CD PROJEKT RED"],
                genres: &["RPG", "Open World", "Sci-fi"],
                tags: Some(&["Cyberpunk", "First-Person", "Story Rich"]),
                rating: Some(86.0),
                players: Some("1"),
                hltb: Some([26.0, 62.0, 104.0]),
                ach: Some([25, 57]),
                current_players: Some(136_228),
                peak_players: Some(472_962),
                website: Some("https://www.cyberpunk.net"),
                ..Default::default()
            },
            sgdb: "5236",
            hltb_id: "2127",
            screenshots: &[
                "2f649b68d579bf87011487d29bc4ccbfdd97d34f",
                "+900f9bda156599fcd235f08ffb64667f9baa1afe",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 1030300,
            title: "Hollow Knight: Silksong",
            folder: "Hollow Knight Silksong",
            playtime: 870,
            store_playtime: 1030,
            last_played: Some(1.0),
            play_count: 12,
            added: 54.0,
            meta: MetaInput {
                desc: "Play as Hornet, princess-protector of Hallownest, captured and \
                    carried to the kingdom of Pharloom. Climb from its silk-choked depths \
                    toward the shining citadel, using needle, thread and acrobatics \
                    against more than a hundred and fifty new foes.",
                short: "Hornet's own adventure: faster, higher and crueller than Hallownest.",
                released: "2025-09-04",
                dev: &["Team Cherry"],
                publ: &["Team Cherry"],
                genres: &["Metroidvania", "Action", "Adventure"],
                tags: Some(&["Indie", "Difficult", "Atmospheric"]),
                rating: Some(90.0),
                players: Some("1"),
                hltb: Some([35.0, 55.0, 80.0]),
                ach: Some([9, 52]),
                current_players: Some(5_797),
                peak_players: Some(58_642),
                website: Some("http://hollowknightsilksong.com/"),
                ..Default::default()
            },
            sgdb: "5255226",
            hltb_id: "70119",
            screenshots: &[
                "+26950369fe4b03c2268620eb9815c8a246aa0b06",
                "+09ccaa6c16f158f9df8298feb5d196098506a028",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 588650,
            title: "Dead Cells",
            folder: "Dead Cells",
            playtime: 1510,
            store_playtime: 2290,
            last_played: Some(8.0),
            play_count: 46,
            added: 700.0,
            meta: MetaInput {
                desc: "A roguelite action-platformer in which a blob of cells pilots a \
                    headless body through an island prison that reshuffles with every \
                    run. Permanent unlocks, dozens of weapons and no checkpoints: die, \
                    learn, and come back faster.",
                short: "Roguelite action-platformer with fluid combat and no second chances.",
                released: "2018-08-07",
                dev: &["Motion Twin", "Evil Empire"],
                publ: &["Motion Twin"],
                genres: &["Roguelike", "Action", "Metroidvania"],
                tags: Some(&["Indie", "Pixel Graphics", "Difficult"]),
                rating: Some(89.0),
                players: Some("1"),
                hltb: Some([17.0, 42.0, 146.0]),
                ach: Some([40, 121]),
                current_players: Some(1_784),
                peak_players: Some(19_821),
                website: Some("https://dead-cells.com/"),
                ..Default::default()
            },
            sgdb: "5234",
            hltb_id: "44262",
            screenshots: &[
                "ac28000ade40cc2fe5c128f32ac98ba33c008a7a",
                "7bde51ea6c8f6289e85ea1d8c1c941e1f8bfee91",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 646570,
            title: "Slay the Spire",
            folder: "SlayTheSpire",
            playtime: 2280,
            store_playtime: 3875,
            last_played: Some(16.0),
            play_count: 71,
            added: 800.0,
            meta: MetaInput {
                desc: "Card games meet roguelikes: pick a character, build a deck from the \
                    cards you find, and climb a spire that changes with every attempt. \
                    Relics bend the rules, and the best runs come from combinations \
                    nobody planned.",
                short: "The deck-building roguelike that defined the genre.",
                released: "2019-01-23",
                dev: &["Mega Crit"],
                publ: &["Mega Crit"],
                genres: &["Strategy", "Card Game", "Roguelike"],
                tags: Some(&["Indie", "Turn-Based", "Replay Value"]),
                rating: Some(89.0),
                players: Some("1"),
                hltb: Some([25.0, 70.0, 244.0]),
                ach: Some([23, 46]),
                current_players: Some(4_694),
                peak_players: Some(247_837),
                website: Some("https://www.megacrit.com/"),
                ..Default::default()
            },
            sgdb: "5231",
            hltb_id: "51072",
            screenshots: &[
                "c171816f7ecd35b5b46d2fa27532f4c5b8ca3cc5",
                "01aa3e7759e457bfbf2422f31c325d7b3ba8a6eb",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 803330,
            title: "Destroy All Humans!",
            folder: "Destroy All Humans",
            playtime: 95,
            store_playtime: 410,
            last_played: Some(28.0),
            play_count: 3,
            added: 365.0,
            meta: MetaInput {
                desc: "Crypto-137 returns in a faithful remake of the 2005 cult classic: \
                    terrorise 1950s America with a flying saucer, a death ray and the \
                    infamous anal probe, harvest human brains and keep the Furon empire's \
                    DNA supply flowing.",
                short: "Remake of the 2005 alien-invasion sandbox, now with much nicer \
                    explosions.",
                released: "2020-07-28",
                dev: &["Black Forest Games", "Pandemic Studios"],
                publ: &["THQ Nordic"],
                genres: &["Action", "Adventure", "Comedy"],
                tags: Some(&["Third-Person", "Aliens", "Remake"]),
                rating: Some(68.0),
                players: Some("1"),
                hltb: Some([9.0, 13.0, 20.0]),
                ach: Some([6, 40]),
                current_players: Some(40),
                peak_players: Some(0),
                website: Some("https://destroyallhumans.thqnordic.com/"),
                ..Default::default()
            },
            sgdb: "5253270",
            hltb_id: "73214",
            screenshots: &[
                "7da9673923fbe10147ab48c9e2d39e4ce2868c7d",
                "394f931e0d2487158840e77b6093c2510b30453d",
            ],
            ..Default::default()
        }),
        steam(SteamSeed {
            app_id: 553850,
            title: "Helldivers 2",
            folder: "Helldivers 2",
            playtime: 1980,
            store_playtime: 2560,
            last_played: Some(1.3),
            play_count: 35,
            added: 240.0,
            meta: MetaInput {
                desc: "Spread Managed Democracy across the galaxy in a four-player co-op \
                    shooter where friendly fire is always on and the stratagems you call \
                    down are as dangerous to you as to the bugs. A live galactic war \
                    decides which planets need you next.",
                short: "Chaotic four-player co-op shooter in service of Super Earth.",
                released: "2024-02-08",
                dev: &["Arrowhead Game Studios"],
                publ: &["PlayStation Publishing"],
                genres: &["Shooter", "Co-op", "Action"],
                tags: Some(&["Third-Person", "Online Co-op", "Sci-fi"]),
                rating: Some(82.0),
                players: Some("1-4 online"),
                hltb: Some([26.0, 68.0, 150.0]),
                ach: Some([21, 38]),
                current_players: Some(36_685),
                peak_players: Some(1_063_450),
                website: Some("https://www.playstation.com/games/helldivers-2/pc/"),
                ..Default::default()
            },
            sgdb: "5261398",
            hltb_id: "123457",
            screenshots: &[
                "+aed08979e15f54798f287dd8820fb5838476b5fa",
                "+71ef7c65fcf63ff974ce42150190c0420c66c72b",
            ],
            ..Default::default()
        }),
        // A tool, not a game: Steam tags it Utilities, so its difficulty is the N/A (Tools) label (shared difficulty).
        steam(SteamSeed {
            app_id: 431960,
            title: "Wallpaper Engine",
            folder: "wallpaper_engine",
            playtime: 95,
            store_playtime: 4200,
            last_played: Some(6.0),
            play_count: 12,
            added: 320.0,
            meta: MetaInput {
                desc: "Use animated wallpapers on your desktop: pick from the Workshop or \
                    make your own scenes, videos and web wallpapers in the built-in \
                    editor.",
                short: "Animated desktop wallpapers with a Workshop and an editor.",
                released: "2018-11-16",
                dev: &["Wallpaper Engine Team"],
                publ: &["Wallpaper Engine Team"],
                genres: &["Casual", "Indie"],
                tags: Some(&["Utilities", "Design & Illustration", "Software"]),
                rating: Some(97.0),
                players: Some("1"),
                hltb: Some([10.0, 20.0, 40.0]),
                current_players: Some(71_500),
                peak_players: Some(119_800),
                ..Default::default()
            },
            sgdb: "",
            hltb_id: "",
            screenshots: &[
                "5aec3335b1ae2300aa91da990d7e24541ddcf68d",
                "39ed0a9730b67a930acb8ceed221cc968bee7731",
            ],
            ..Default::default()
        }),
    ]
});

const EPIC_DIR: &str = "C:\\Program Files\\Epic Games\\";
const GOG_DIR: &str = "C:\\Program Files (x86)\\GOG Galaxy\\Games\\";
const EA_DIR: &str = "C:\\Program Files\\EA Games\\";
const BATTLENET_EXE: &str = "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe";

static STORE_GAMES: LazyLock<Vec<Seed>> = LazyLock::new(|| {
    vec![
        Seed {
            source: SourceId::Epic,
            external_id: "Calluna".into(),
            platform_id: "epic".into(),
            title: "Control".into(),
            install_dir: Some(format!("{EPIC_DIR}Control")),
            launch: LaunchSpec::Uri {
                uri: "com.epicgames.launcher://apps/Calluna?action=launch&silent=true".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{EPIC_DIR}Control"),
            },
            playtime: 720,
            last_played: Some(17.0),
            play_count: 11,
            added: 340.0,
            metadata: meta(MetaInput {
                desc: "Jesse Faden walks into the Federal Bureau of Control looking for her \
                    brother and leaves as its Director, armed with a shape-shifting \
                    Service Weapon and powers borrowed from the Oldest House itself. The \
                    Ultimate Edition includes both expansions.",
                short: "Supernatural third-person shooter inside a brutalist building that \
                    will not sit still.",
                released: "2019-08-27",
                dev: &["Remedy Entertainment"],
                publ: &["Remedy Entertainment"],
                genres: &["Action", "Adventure", "Supernatural"],
                tags: Some(&["Third-Person", "Story Rich", "Physics"]),
                rating: Some(85.0),
                players: Some("1"),
                hltb: Some([11.5, 18.5, 27.0]),
                ach: Some([12, 67]),
                store: Some("https://store.epicgames.com/en-US/p/control".into()),
                website: Some("https://controlgame.com"),
                sources: sources(&[
                    ("steamgriddb", "5261"),
                    ("igdb", "26192"),
                    ("hltb", "57432"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                870780,
                Some(&[
                    "8376498631b089e52fb5c75ffe119e0de5e6aed1",
                    "5a16ce565951479e142c56a23f19d88333d84945",
                ]),
            ),
            extra: extra(
                json!({"appName":"Calluna","namespace":"calluna","epicNamespace":"calluna"}),
            ),
            ..Default::default()
        },
        Seed {
            source: SourceId::Epic,
            external_id: "Sugar".into(),
            platform_id: "epic".into(),
            title: "Rocket League".into(),
            install_dir: Some(format!("{EPIC_DIR}rocketleague")),
            launch: LaunchSpec::Uri {
                uri: "com.epicgames.launcher://apps/Sugar?action=launch&silent=true".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{EPIC_DIR}rocketleague"),
            },
            hidden: Some(true),
            playtime: 2400,
            last_played: Some(26.0),
            play_count: 120,
            added: 1200.0,
            metadata: meta(MetaInput {
                desc: "Soccer, but the players are rocket-powered cars that can fly. \
                    Five-minute matches, ranked ladders and a skill ceiling that keeps \
                    climbing a decade on.",
                short: "Car soccer with boost, aerials and very short matches.",
                released: "2015-07-07",
                dev: &["Psyonix"],
                publ: &["Psyonix"],
                genres: &["Sports", "Racing", "Multiplayer"],
                tags: Some(&["Competitive", "Free to Play", "Physics"]),
                rating: Some(86.0),
                players: Some("1-8 online"),
                ach: Some([40, 88]),
                store: Some("https://store.epicgames.com/en-US/p/rocket-league".into()),
                website: Some("http://www.rocketleague.com/"),
                sources: sources(&[("steamgriddb", "5223"), ("igdb", "11198")]),
                ..Default::default()
            }),
            media: steam_art(
                252950,
                Some(&[
                    "+4fa01c320d22f31d78fd9fcb27dbd3bd8871b903",
                    "+23e7d4fcf10475923be9078e55b449b7fc9792d9",
                ]),
            ),
            extra: extra(json!({"appName":"Sugar","namespace":"sugar","epicNamespace":"sugar"})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Epic,
            external_id: "AlanWake2".into(),
            platform_id: "epic".into(),
            title: "Alan Wake 2".into(),
            install_dir: Some(format!("{EPIC_DIR}Alan Wake 2")),
            launch: LaunchSpec::Uri {
                uri: "com.epicgames.launcher://apps/AlanWake2?action=launch&silent=true".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{EPIC_DIR}Alan Wake 2"),
            },
            playtime: 0,
            play_count: 0,
            added: 20.0,
            // Installed last week; the scrape found nothing, so the UI shows the placeholder cover and no description.
            metadata: GameMetadata::default(),
            media: GameMedia::default(),
            metadata_status: Some(GameMetadataStatus::Failed),
            extra: extra(
                json!({"appName":"AlanWake2","namespace":"alanwake2","epicNamespace":"alanwake2"}),
            ),
            ..Default::default()
        },
        Seed {
            source: SourceId::Gog,
            external_id: "1495134320".into(),
            platform_id: "gog".into(),
            title: "The Witcher 3: Wild Hunt".into(),
            install_dir: Some(format!("{GOG_DIR}The Witcher 3 Wild Hunt GOTY")),
            exe_path: Some(format!(
                "{GOG_DIR}The Witcher 3 Wild Hunt GOTY\\bin\\x64\\witcher3.exe"
            )),
            launch: LaunchSpec::Exec {
                file: format!("{GOG_DIR}The Witcher 3 Wild Hunt GOTY\\bin\\x64\\witcher3.exe"),
                args: vec![],
                cwd: Some(format!("{GOG_DIR}The Witcher 3 Wild Hunt GOTY\\bin\\x64")),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{GOG_DIR}The Witcher 3 Wild Hunt GOTY"),
            },
            playtime: 5400,
            last_played: Some(20.0),
            play_count: 48,
            added: 1100.0,
            metadata: meta(MetaInput {
                desc: "Geralt of Rivia hunts for Ciri across a war-torn continent in a \
                    story-driven open world where every contract has a twist. The Game of \
                    the Year edition includes Hearts of Stone and Blood and Wine, which \
                    many consider the best part.",
                short: "Story-heavy open-world RPG about a monster hunter and the people who \
                    hire him.",
                released: "2015-05-19",
                dev: &["CD PROJEKT RED"],
                publ: &["CD PROJEKT RED"],
                genres: &["RPG", "Open World", "Adventure"],
                tags: Some(&["Story Rich", "Dark Fantasy", "Mature"]),
                rating: Some(93.0),
                players: Some("1"),
                hltb: Some([51.5, 104.0, 174.0]),
                ach: Some([51, 78]),
                store: Some(
                    "https://www.gog.com/game/\
                    the_witcher_3_wild_hunt_game_of_the_year_edition"
                        .into(),
                ),
                website: Some("https://www.thewitcher.com/witcher3"),
                sources: sources(&[
                    ("gog", "1495134320"),
                    ("steamgriddb", "5239"),
                    ("hltb", "10270"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                292030,
                Some(&[
                    "+f7f564ecedd09b3e503b071a637aeefdedbeedd8",
                    "+0a38e4d0d57f15934772dbe09b322d08132d5518",
                ]),
            ),
            extra: extra(json!({"productId":1495134320})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Gog,
            external_id: "1419400137".into(),
            platform_id: "gog".into(),
            title: "Disco Elysium: The Final Cut".into(),
            install_dir: Some(format!("{GOG_DIR}Disco Elysium")),
            exe_path: Some(format!("{GOG_DIR}Disco Elysium\\disco.exe")),
            launch: LaunchSpec::Exec {
                file: format!("{GOG_DIR}Disco Elysium\\disco.exe"),
                args: vec![],
                cwd: Some(format!("{GOG_DIR}Disco Elysium")),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{GOG_DIR}Disco Elysium"),
            },
            playtime: 1380,
            last_played: Some(23.0),
            play_count: 19,
            added: 640.0,
            metadata: meta(MetaInput {
                desc: "Wake up hungover in Revachol with no memory, a murder to solve and a \
                    skill system that argues with you inside your own head. There is no \
                    combat to speak of; dice rolls, dialogue and the ideologies you adopt \
                    decide what kind of detective you become.",
                short: "Detective RPG where your own skills are the loudest characters.",
                released: "2019-10-15",
                dev: &["ZA/UM"],
                publ: &["ZA/UM"],
                genres: &["RPG", "Detective", "Narrative"],
                tags: Some(&["Story Rich", "Isometric", "Choices Matter"]),
                rating: Some(97.0),
                players: Some("1"),
                hltb: Some([21.5, 31.0, 45.0]),
                ach: Some([14, 45]),
                store: Some("https://www.gog.com/game/disco_elysium".into()),
                website: Some("http://www.zaumstudio.com"),
                sources: sources(&[
                    ("gog", "1419400137"),
                    ("steamgriddb", "5230"),
                    ("hltb", "41796"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                632470,
                Some(&[
                    "b3694e99ffdb686d1bbbbe16a540d3d2ccd509c4",
                    "9125a718ee9ba85386ae5d4eb820f3266073fc97",
                ]),
            ),
            extra: extra(json!({"productId":1419400137})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Gog,
            external_id: "1456460669".into(),
            platform_id: "gog".into(),
            title: "Baldur's Gate 3".into(),
            install_dir: Some(format!("{GOG_DIR}Baldurs Gate 3")),
            exe_path: Some(format!("{GOG_DIR}Baldurs Gate 3\\bin\\bg3_dx11.exe")),
            launch: LaunchSpec::Exec {
                file: format!("{GOG_DIR}Baldurs Gate 3\\bin\\bg3_dx11.exe"),
                args: vec![],
                cwd: Some(format!("{GOG_DIR}Baldurs Gate 3\\bin")),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{GOG_DIR}Baldurs Gate 3"),
            },
            playtime: 6100,
            last_played: Some(5.0),
            play_count: 52,
            added: 420.0,
            metadata: meta(MetaInput {
                desc: "Gather a party of misfits, each with a tadpole in their skull, and \
                    make your way to Baldur's Gate in a turn-based adaptation of Dungeons \
                    & Dragons 5th edition. Nearly everything reacts to what you do, \
                    including the people you decide to romance.",
                short: "Enormous turn-based D&D RPG with real consequences for your choices.",
                released: "2023-08-03",
                dev: &["Larian Studios"],
                publ: &["Larian Studios"],
                genres: &["RPG", "Strategy", "Adventure"],
                tags: Some(&["Turn-Based", "Party-Based", "Co-op"]),
                rating: Some(96.0),
                players: Some("1-4"),
                hltb: Some([69.0, 120.0, 165.0]),
                ach: Some([20, 54]),
                store: Some("https://www.gog.com/game/baldurs_gate_iii".into()),
                website: Some("https://baldursgate3.game"),
                sources: sources(&[
                    ("gog", "1456460669"),
                    ("steamgriddb", "5259463"),
                    ("hltb", "68033"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                1086940,
                Some(&[
                    "c73bc54415178c07fef85f54ee26621728c77504",
                    "73d93bea842b93914d966622104dcb8c0f42972b",
                ]),
            ),
            extra: extra(json!({"productId":1456460669})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Ea,
            external_id: "Origin.OFR.50.0003727".into(),
            platform_id: "ea".into(),
            title: "It Takes Two".into(),
            install_dir: Some(format!("{EA_DIR}It Takes Two")),
            launch: LaunchSpec::Uri {
                uri: "origin2://game/launch?offerIds=Origin.OFR.50.0003727&autoDownload=1".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{EA_DIR}It Takes Two"),
            },
            playtime: 760,
            last_played: Some(12.0),
            play_count: 9,
            added: 250.0,
            metadata: meta(MetaInput {
                desc: "Cody and May have been turned into dolls by their daughter's tears, \
                    and the only way back is to cooperate. Every chapter hands the two \
                    players a different pair of abilities, and the game never repeats \
                    itself.",
                short: "Two-player-only co-op platformer about a couple that has stopped \
                    listening.",
                released: "2021-03-26",
                dev: &["Hazelight Studios"],
                publ: &["Electronic Arts"],
                genres: &["Adventure", "Platformer", "Co-op"],
                tags: Some(&["Split Screen", "Story Rich", "Puzzle"]),
                rating: Some(89.0),
                players: Some("2"),
                hltb: Some([12.5, 15.0, 20.0]),
                ach: Some([20, 20]),
                store: Some("https://www.ea.com/games/it-takes-two".into()),
                sources: sources(&[
                    ("steamgriddb", "5253851"),
                    ("igdb", "136276"),
                    ("hltb", "79536"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                1426210,
                Some(&[
                    "3e59753eefaba9a7704a18e902b48e8d38e95e0b",
                    "6e987a0678b013bfd0073a9ac4703e1f04ca4dea",
                ]),
            ),
            extra: extra(json!({"offerId":"Origin.OFR.50.0003727","contentId":"1008730"})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Ea,
            external_id: "Origin.OFR.50.0004195".into(),
            platform_id: "ea".into(),
            title: "Mass Effect Legendary Edition".into(),
            install_dir: Some(format!("{EA_DIR}Mass Effect Legendary Edition")),
            launch: LaunchSpec::Uri {
                uri: "origin2://game/launch?offerIds=Origin.OFR.50.0004195&autoDownload=1".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{EA_DIR}Mass Effect Legendary Edition"),
            },
            playtime: 2900,
            last_played: Some(25.0),
            play_count: 31,
            added: 620.0,
            metadata: meta(MetaInput {
                desc: "Commander Shepard's whole trilogy, remastered: the Reapers, the \
                    Normandy and a crew whose fates carry across three games. The first \
                    game's combat has been reworked so it no longer feels like a \
                    different series.",
                short: "The complete Mass Effect trilogy with every DLC, remastered.",
                released: "2021-05-14",
                dev: &["BioWare"],
                publ: &["Electronic Arts"],
                genres: &["RPG", "Shooter", "Sci-fi"],
                tags: Some(&["Third-Person", "Story Rich", "Space"]),
                rating: Some(86.0),
                players: Some("1"),
                hltb: Some([78.0, 118.0, 170.0]),
                ach: Some([60, 127]),
                store: Some(
                    "https://www.ea.com/games/mass-effect/mass-effect-legendary-edition".into(),
                ),
                sources: sources(&[
                    ("steamgriddb", "5254018"),
                    ("igdb", "144019"),
                    ("hltb", "86130"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                1328670,
                Some(&[
                    "3cfdbd8a5d94f9005d33ba17bb6b163dc458ddf7",
                    "4e226eb092381ba6c4ea9c164a1d18574c993a8a",
                ]),
            ),
            extra: extra(json!({"offerId":"Origin.OFR.50.0004195","contentId":"1012330"})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Battlenet,
            external_id: "Fen".into(),
            platform_id: "battlenet".into(),
            title: "Diablo IV".into(),
            install_dir: Some("C:\\Program Files (x86)\\Diablo IV".into()),
            exe_path: Some("C:\\Program Files (x86)\\Diablo IV\\Diablo IV.exe".into()),
            launch: LaunchSpec::Exec {
                file: BATTLENET_EXE.into(),
                args: strings(&["--exec=launch Fen"]),
                cwd: None,
            },
            tracking: TrackingSpec::Process {
                process_names: strings(&["Diablo IV"]),
            },
            playtime: 1650,
            last_played: Some(10.0),
            play_count: 24,
            added: 330.0,
            metadata: meta(MetaInput {
                desc: "Lilith has returned to Sanctuary and the world is darker for it. Five \
                    classes, a shared open world, seasonal ladders and a loot grind that \
                    only really starts once the campaign ends.",
                short: "Gothic online action RPG with a shared open world and seasons.",
                released: "2023-06-06",
                dev: &["Blizzard Entertainment"],
                publ: &["Blizzard Entertainment"],
                genres: &["Action RPG", "Hack and Slash", "Online"],
                tags: Some(&["Loot", "Dark Fantasy", "Co-op"]),
                rating: Some(86.0),
                players: Some("1-4 online"),
                hltb: Some([26.0, 73.0, 190.0]),
                ach: Some([11, 45]),
                store: Some("https://diablo4.blizzard.com/".into()),
                sources: sources(&[
                    ("steamgriddb", "5259291"),
                    ("igdb", "120"),
                    ("hltb", "101421"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                2344520,
                Some(&[
                    "+8512b560be0ddef49cb0da366b7d2ddf5df18cab",
                    "+24952fc1c8779c9a7a555c01489c76f9814f70a7",
                ]),
            ),
            extra: extra(json!({"productCode":"Fen"})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Battlenet,
            external_id: "Pro".into(),
            platform_id: "battlenet".into(),
            title: "Overwatch 2".into(),
            install_dir: Some("C:\\Program Files (x86)\\Overwatch".into()),
            exe_path: Some("C:\\Program Files (x86)\\Overwatch\\_retail_\\Overwatch.exe".into()),
            launch: LaunchSpec::Exec {
                file: BATTLENET_EXE.into(),
                args: strings(&["--exec=launch Pro"]),
                cwd: None,
            },
            tracking: TrackingSpec::Process {
                process_names: strings(&["Overwatch"]),
            },
            playtime: 3300,
            last_played: Some(19.0),
            play_count: 140,
            added: 1000.0,
            metadata: meta(MetaInput {
                desc: "Blizzard's team shooter in its free-to-play 5v5 form: a roster of \
                    heroes with wildly different kits, objective modes built around \
                    pushing and holding, and a competitive scene that still argues about \
                    every balance patch.",
                short: "Free-to-play 5v5 hero shooter.",
                released: "2022-10-04",
                dev: &["Blizzard Entertainment"],
                publ: &["Blizzard Entertainment"],
                genres: &["Shooter", "Hero Shooter", "Multiplayer"],
                tags: Some(&["Competitive", "Free to Play", "Team-Based"]),
                rating: Some(79.0),
                players: Some("5v5 online"),
                ach: Some([33, 164]),
                store: Some("https://overwatch.blizzard.com/".into()),
                sources: sources(&[("steamgriddb", "5259319"), ("igdb", "160062")]),
                ..Default::default()
            }),
            media: steam_art(
                2357570,
                Some(&[
                    "+c48aa3d3379473f92df5f2665e1a28144900b1f8",
                    "+6cea8a8817ae0a8dd5198052ffeba742b1a90b8e",
                ]),
            ),
            extra: extra(json!({"productCode":"Pro"})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Ubisoft,
            external_id: "5541".into(),
            platform_id: "ubisoft".into(),
            title: "Assassin's Creed Valhalla".into(),
            install_dir: Some(
                "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game \
                    Launcher\\games\\Assassin's Creed Valhalla"
                    .into(),
            ),
            launch: LaunchSpec::Uri {
                uri: "uplay://launch/5541/0".into(),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game \
                    Launcher\\games\\Assassin's Creed Valhalla"
                    .into(),
            },
            installed: Some(false),
            playtime: 1420,
            last_played: Some(29.0),
            play_count: 18,
            added: 700.0,
            metadata: meta(MetaInput {
                desc: "Lead Eivor's clan from Norway to the kingdoms of ninth-century \
                    England, raiding monasteries, building a settlement and getting \
                    tangled in the Hidden Ones' long war with the Order of the Ancients.",
                short: "Viking-era open-world Assassin's Creed with raids and settlement \
                    building.",
                released: "2020-11-10",
                dev: &["Ubisoft Montreal"],
                publ: &["Ubisoft"],
                genres: &["Action", "RPG", "Open World"],
                tags: Some(&["Vikings", "Stealth", "Historical"]),
                rating: Some(80.0),
                players: Some("1"),
                hltb: Some([61.0, 100.0, 150.0]),
                ach: Some([40, 92]),
                store: Some(
                    "https://store.ubisoft.com/us/assassins-creed-valhalla/\
                    5e8e8fb15cdf9a12c8a4e7d6.html"
                        .into(),
                ),
                website: Some("http://www.assassinscreed.com"),
                sources: sources(&[
                    ("steamgriddb", "5251819"),
                    ("igdb", "115653"),
                    ("hltb", "78548"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                2208920,
                Some(&[
                    "103481084a59b34837113daf27c04679caf743f3",
                    "e7310b36689ec722d2ea4643efc15bd8fa720c67",
                ]),
            ),
            extra: extra(json!({"ubisoftId":5541})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Xbox,
            external_id: "Microsoft.624F8B84B80_8wekyb3d8bbwe".into(),
            platform_id: STORE_PLATFORMS[&StoreSourceId::Xbox].id.clone(),
            title: "Forza Horizon 5".into(),
            install_dir: Some("C:\\XboxGames\\Forza Horizon 5\\Content".into()),
            launch: LaunchSpec::Uwp {
                aumid: "Microsoft.624F8B84B80_8wekyb3d8bbwe!App".into(),
            },
            tracking: TrackingSpec::Uwp {
                package_family_name: "Microsoft.624F8B84B80_8wekyb3d8bbwe".into(),
            },
            playtime: 1210,
            last_played: Some(9.0),
            play_count: 26,
            added: 500.0,
            metadata: meta(MetaInput {
                desc: "An open-world festival of driving set in a condensed Mexico: jungles, \
                    deserts, a live volcano and hundreds of cars to collect. Seasons \
                    change the roads weekly and almost every event can be played with \
                    friends.",
                short: "Open-world arcade racer across a compact, gorgeous Mexico.",
                released: "2021-11-09",
                dev: &["Playground Games"],
                publ: &["Xbox Game Studios"],
                genres: &["Racing", "Open World", "Simulation"],
                tags: Some(&["Driving", "Multiplayer", "Photo Mode"]),
                rating: Some(92.0),
                players: Some("1-12 online"),
                hltb: Some([19.5, 70.0, 290.0]),
                ach: Some([72, 164]),
                store: Some(
                    "https://www.xbox.com/en-US/games/store/forza-horizon-5/9NKX70BBCDRN".into(),
                ),
                website: Some("https://forza.net/horizon"),
                sources: sources(&[
                    ("steamgriddb", "5253964"),
                    ("igdb", "136879"),
                    ("hltb", "93839"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                1551360,
                Some(&[
                    "cf56e25a0290556ba83229eb0ab370d10be0407c",
                    "00f0090174380eeaf8753bd3d1028b6772c3aebf",
                ]),
            ),
            extra: extra(
                json!({"packageFullName":"Microsoft.624F8B84B80_3.1.0.0_x64__8wekyb3d8bbwe","storeId":"9NKX70BBCDRN"}),
            ),
            ..Default::default()
        },
        Seed {
            source: SourceId::Manual,
            external_id: "c:/games/balatro/balatro.exe".into(),
            platform_id: PC_PLATFORM.id.clone(),
            title: "Balatro".into(),
            install_dir: Some("C:\\Games\\Balatro".into()),
            exe_path: Some("C:\\Games\\Balatro\\Balatro.exe".into()),
            launch: LaunchSpec::Exec {
                file: "C:\\Games\\Balatro\\Balatro.exe".into(),
                args: vec![],
                cwd: Some("C:\\Games\\Balatro".into()),
            },
            tracking: TrackingSpec::Spawned,
            playtime: 1890,
            last_played: Some(2.5),
            play_count: 66,
            added: 150.0,
            metadata: meta(MetaInput {
                desc: "Poker hands are your attack, Jokers are your build, and the score \
                    requirements grow exponentially. A roguelike deck-builder that looks \
                    like a casino machine and plays like a maths problem you cannot put \
                    down.",
                short: "Poker-themed roguelike deck-builder with 150 Jokers.",
                released: "2024-02-20",
                dev: &["LocalThunk"],
                publ: &["Playstack"],
                genres: &["Card Game", "Roguelike", "Strategy"],
                tags: Some(&["Indie", "Poker", "Replay Value"]),
                rating: Some(90.0),
                players: Some("1"),
                hltb: Some([31.0, 77.0, 200.0]),
                website: Some("https://www.playbalatro.com/"),
                sources: sources(&[
                    ("steamgriddb", "5323434"),
                    ("igdb", "257045"),
                    ("hltb", "125573"),
                ]),
                ..Default::default()
            }),
            media: steam_art(
                2379780,
                Some(&[
                    "+96208723dbedef49d71bf1b0a74aee1689018c50",
                    "4862112e5030f74a5818cd4c31347d699ac5adf3",
                ]),
            ),
            ..Default::default()
        },
        // Launch options (shared launch_options): two games that ask how to start them at Play (the launch chooser).
        Seed {
            source: SourceId::Gog,
            external_id: "1454587428".into(),
            platform_id: "gog".into(),
            title: "Fallout: New Vegas".into(),
            install_dir: Some(format!("{GOG_DIR}Fallout New Vegas")),
            exe_path: Some(format!("{GOG_DIR}Fallout New Vegas\\FalloutNVLauncher.exe")),
            launch: LaunchSpec::Exec {
                file: format!("{GOG_DIR}Fallout New Vegas\\FalloutNVLauncher.exe"),
                args: vec![],
                cwd: Some(format!("{GOG_DIR}Fallout New Vegas")),
            },
            tracking: TrackingSpec::InstallDir {
                install_dir: format!("{GOG_DIR}Fallout New Vegas"),
            },
            launch_name: Some("Fallout: New Vegas".into()),
            launch_options: Some(vec![
                LaunchOption {
                    id: "gog:5d1c0a9e3b".into(),
                    name: "Fallout: New Vegas (game only)".into(),
                    spec: LaunchSpec::Exec {
                        file: format!("{GOG_DIR}Fallout New Vegas\\FalloutNV.exe"),
                        args: vec![],
                        cwd: Some(format!("{GOG_DIR}Fallout New Vegas")),
                    },
                    is_play: true,
                    source: LaunchOptionSource::Store,
                    exe_path: Some(format!("{GOG_DIR}Fallout New Vegas\\FalloutNV.exe")),
                    suggested: None,
                },
                LaunchOption {
                    id: "gog:8e2f47b1c6".into(),
                    name: "G.E.C.K.".into(),
                    spec: LaunchSpec::Exec {
                        file: format!("{GOG_DIR}Fallout New Vegas\\GECK.exe"),
                        args: strings(&["-editor"]),
                        cwd: Some(format!("{GOG_DIR}Fallout New Vegas")),
                    },
                    is_play: false,
                    source: LaunchOptionSource::Store,
                    exe_path: Some(format!("{GOG_DIR}Fallout New Vegas\\GECK.exe")),
                    suggested: None,
                },
            ]),
            playtime: 2240,
            last_played: Some(18.0),
            play_count: 30,
            added: 900.0,
            metadata: meta(MetaInput {
                desc: "A courier left for dead in the Mojave wakes up with a bullet in the \
                    head and a package to recover. Factions fight over the Hoover Dam, \
                    and almost every quest can be solved with a gun, a skill check or a \
                    well-placed lie.",
                short: "Post-apocalyptic RPG in the Mojave where factions fight over a dam.",
                released: "2010-10-19",
                dev: &["Obsidian Entertainment"],
                publ: &["Bethesda Softworks"],
                genres: &["RPG", "Open World", "Shooter"],
                tags: Some(&["Post-apocalyptic", "Choices Matter", "Moddable"]),
                rating: Some(84.0),
                players: Some("1"),
                hltb: Some([27.0, 57.0, 125.0]),
                store: Some("https://www.gog.com/game/fallout_new_vegas_ultimate_edition".into()),
                sources: sources(&[("gog", "1454587428")]),
                ..Default::default()
            }),
            media: steam_art(22380, None),
            extra: extra(json!({"productId":1454587428})),
            ..Default::default()
        },
        Seed {
            source: SourceId::Xbox,
            external_id: "Microsoft.Chelan_8wekyb3d8bbwe".into(),
            platform_id: STORE_PLATFORMS[&StoreSourceId::Xbox].id.clone(),
            title: "Halo: The Master Chief Collection".into(),
            install_dir: Some("C:\\XboxGames\\Halo- The Master Chief Collection\\Content".into()),
            exe_path: Some(
                "C:\\XboxGames\\Halo- The Master Chief \
                    Collection\\Content\\mcclauncher.exe"
                    .into(),
            ),
            launch: LaunchSpec::Uwp {
                aumid: "Microsoft.Chelan_8wekyb3d8bbwe!Game".into(),
            },
            tracking: TrackingSpec::Uwp {
                package_family_name: "Microsoft.Chelan_8wekyb3d8bbwe".into(),
            },
            launch_name: Some("Halo: The Master Chief Collection".into()),
            launch_options: Some(vec![LaunchOption {
                id: "xbox:NoAntiCheat".into(),
                name: "Halo: MCC (Anti-Cheat Disabled)".into(),
                spec: LaunchSpec::Uwp {
                    aumid: "Microsoft.Chelan_8wekyb3d8bbwe!NoAntiCheat".into(),
                },
                is_play: true,
                source: LaunchOptionSource::Store,
                exe_path: Some(
                    "C:\\XboxGames\\Halo- The Master Chief \
                    Collection\\Content\\MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe"
                        .into(),
                ),
                suggested: None,
            }]),
            playtime: 3100,
            last_played: Some(12.0),
            play_count: 44,
            added: 700.0,
            metadata: meta(MetaInput {
                desc: "Six Halo campaigns from Combat Evolved to Halo 4 in one collection, \
                    with their multiplayer maps and modes. Start it with anti-cheat for \
                    matchmaking, or without it to play the campaigns with mods.",
                short: "Six Halo games in one collection, with or without anti-cheat.",
                released: "2019-12-03",
                dev: &["343 Industries"],
                publ: &["Xbox Game Studios"],
                genres: &["Shooter", "Action"],
                tags: Some(&["FPS", "Sci-fi", "Multiplayer"]),
                rating: Some(87.0),
                players: Some("1-4"),
                hltb: Some([41.0, 75.0, 180.0]),
                store: Some(
                    "https://www.xbox.com/en-US/games/store/\
                    halo-the-master-chief-collection/9MT8PTGVHX2P"
                        .into(),
                ),
                sources: sources(&[("igdb", "9004")]),
                ..Default::default()
            }),
            media: steam_art(976730, None),
            extra: extra(
                json!({"packageFullName":"Microsoft.Chelan_1.3528.0.0_x64__8wekyb3d8bbwe"}),
            ),
            ..Default::default()
        },
    ]
});

static ROM_GAMES: LazyLock<Vec<Seed>> = LazyLock::new(|| {
    vec![
        // Matched to Xerenge (mock recomp), a setup-program recompilation: its Recompilation page offers to delete the
        // disc image and the game folder PlayOut unpacked for the setup (the Delete dropdown).
        rom(RomSeed {
            hash: "wYBD0iYdiT6xnKRH",
            system_id: "xbox360",
            relative_path: "xbox360/Burnout Revenge (USA).iso",
            title: "Burnout Revenge",
            tags: &["USA"],
            playtime: 95,
            last_played: Some(4.0),
            play_count: 3,
            meta: MetaInput {
                desc: "Takedown-focused racing: shunt rivals and traffic into the scenery \
                    across rush-hour city circuits.",
                short: "Arcade racing built around takedowns.",
                released: "2005-09-13",
                dev: &["Criterion Games"],
                publ: &["Electronic Arts"],
                genres: &["Racing"],
                players: Some("1-6"),
                sources: sources(&[("esde", "Burnout Revenge (USA)")]),
                ..Default::default()
            },
            media: GameMedia::default(),
            ..Default::default()
        }),
        // One game on two systems (lib copies): the Library shows the PS2 copy, both while searching or filtering.
        rom(RomSeed {
            hash: "aupJdZD7FnsqvCvi",
            system_id: "ps2",
            relative_path: "ps2/Spider-Man 2 (USA).iso",
            title: "Spider-Man 2",
            tags: &["USA"],
            playtime: 0,
            play_count: 0,
            meta: MetaInput {
                desc: "Swing through an open Manhattan as Peter Parker, juggling pizza \
                    deliveries, petty crime and Doctor Octopus.",
                short: "The web-swinging open-world movie tie-in.",
                released: "2004-06-28",
                dev: &["Treyarch"],
                publ: &["Activision"],
                genres: &["Action"],
                players: Some("1"),
                sources: sources(&[("esde", "Spider-Man 2 (USA)")]),
                ..Default::default()
            },
            media: GameMedia::default(),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "UujqHpHDzNric7EG",
            system_id: "xbox",
            relative_path: "xbox/Spider-Man 2 (USA).iso",
            title: "Spider-Man 2",
            tags: &["USA"],
            playtime: 0,
            play_count: 0,
            meta: MetaInput {
                desc: "Swing through an open Manhattan as Peter Parker, juggling pizza \
                    deliveries, petty crime and Doctor Octopus.",
                short: "The web-swinging open-world movie tie-in.",
                released: "2004-06-28",
                dev: &["Treyarch"],
                publ: &["Activision"],
                genres: &["Action"],
                players: Some("1"),
                sources: sources(&[("esde", "Spider-Man 2 (USA)")]),
                ..Default::default()
            },
            media: GameMedia::default(),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "teYOOmTQ_LAme9X6",
            system_id: "snes",
            relative_path: "snes/Chrono Trigger (USA).sfc",
            title: "Chrono Trigger",
            tags: &["USA"],
            playtime: 980,
            last_played: Some(4.0),
            play_count: 17,
            favorite: Some(true),
            meta: MetaInput {
                desc: "Crono, Marle and Lucca fall through time at the Millennial Fair and \
                    end up with the fate of 1999 AD in their hands. Multiple endings, no \
                    random battles and a soundtrack people still hum thirty years later.",
                short: "Square's time-travelling 16-bit RPG, as good as its reputation.",
                released: "1995-03-11",
                dev: &["Square"],
                publ: &["Square"],
                genres: &["RPG", "JRPG"],
                lb: Some(&["Role-Playing"]),
                rating: Some(92.0),
                players: Some("1"),
                hltb: Some([23.0, 29.5, 41.0]),
                sources: sources(&[("screenscraper", "3062"), ("esde", "Chrono Trigger (USA)")]),
                ..Default::default()
            },
            // A ROM's screenshots, as its metadata brings them (shown in the game page's screenshot row).
            media: steam_art(
                613830,
                Some(&[
                    "b92c46019720da5518bf69492c1f646f9c67dc29",
                    "fe62096054041c5faf8f8d28b685bcc9bc5cdd77",
                    "0e2d9f93550aa58ec19e3163d120fa6fa4b88189",
                    "9f190f88109757e3212aa39ad6df16b57d6deb81",
                ]),
            ),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "-VT7WTLGXhCK33D6",
            system_id: "psx",
            relative_path: "psx/Crash Bandicoot (USA).chd",
            title: "Crash Bandicoot",
            tags: &["USA"],
            playtime: 210,
            last_played: Some(13.0),
            play_count: 6,
            meta: MetaInput {
                desc: "Spin through Cortex's island levels into the screen, across the \
                    screen and occasionally away from a boulder. The original 1996 \
                    run-and-jump that gave the PlayStation a mascot.",
                short: "The first Crash: 32 levels, one boulder, zero mercy.",
                released: "1996-09-09",
                dev: &["Naughty Dog"],
                publ: &["Sony Computer Entertainment"],
                genres: &["Platformer"],
                rating: Some(80.0),
                players: Some("1"),
                hltb: Some([6.5, 9.5, 14.0]),
                sources: sources(&[("screenscraper", "9594"), ("esde", "Crash Bandicoot (USA)")]),
                ..Default::default()
            },
            media: steam_art(731490, None),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "9VDyYAK7IZj7rckk",
            system_id: "n64",
            relative_path: "n64/Doom 64 (USA).z64",
            title: "Doom 64",
            tags: &["USA"],
            playtime: 180,
            last_played: Some(18.0),
            play_count: 5,
            meta: MetaInput {
                desc: "Midway's moodier, darker Doom built for the Nintendo 64: new sprites, \
                    new levels, the Unmaker and a soundtrack of ambient dread instead of \
                    guitars.",
                short: "The N64-exclusive Doom, darker and slower than its PC cousins.",
                released: "1997-03-31",
                dev: &["Midway Games"],
                publ: &["Midway Games"],
                genres: &["Shooter", "FPS"],
                rating: Some(76.0),
                players: Some("1"),
                hltb: Some([6.0, 8.0, 10.0]),
                sources: sources(&[("screenscraper", "1569"), ("esde", "Doom 64 (USA)")]),
                ..Default::default()
            },
            media: steam_art(1148590, None),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "Em4t6XfIRabeWLds",
            system_id: "gba",
            relative_path: "gba/Castlevania - Aria of Sorrow (USA).gba",
            title: "Castlevania: Aria of Sorrow",
            tags: &["USA"],
            playtime: 420,
            last_played: Some(21.0),
            play_count: 8,
            meta: MetaInput {
                desc: "In 2035, Soma Cruz is pulled into Dracula's castle during an eclipse \
                    and discovers he can absorb the souls of the monsters he kills. The \
                    soul system makes this the GBA Castlevania people keep replaying.",
                short: "The best of the GBA Castlevanias, with the soul-collecting system.",
                released: "2003-05-06",
                dev: &["Konami"],
                publ: &["Konami"],
                genres: &["Action", "Metroidvania"],
                rating: Some(91.0),
                players: Some("1"),
                hltb: Some([8.5, 11.5, 21.5]),
                sources: sources(&[
                    ("screenscraper", "3107"),
                    ("esde", "Castlevania - Aria of Sorrow (USA)"),
                ]),
                ..Default::default()
            },
            media: steam_art(1552550, None),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "J0ObT-tclQ1dxnSu",
            system_id: "switch",
            relative_path: "switch/Metroid Dread [0100A96014FD0000][v0].nsp",
            title: "Metroid Dread",
            tags: &["0100A96014FD0000", "v0"],
            playtime: 0,
            play_count: 0,
            meta: MetaInput {
                desc: "Samus lands on ZDR hunting the X parasite and is hunted in turn by \
                    the E.M.M.I. robots that stalk sealed sections of the planet. The \
                    fastest, most fluid 2D Metroid, and the end of the story that began \
                    in 1986.",
                short: "2D Metroid finale with relentless E.M.M.I. stalkers.",
                released: "2021-10-08",
                dev: &["MercurySteam", "Nintendo EPD"],
                publ: &["Nintendo"],
                genres: &["Action", "Metroidvania"],
                rating: Some(88.0),
                players: Some("1"),
                hltb: Some([8.5, 11.5, 15.5]),
                sources: sources(&[("esde", "Metroid Dread")]),
                ..Default::default()
            },
            // ES-DE had the gamelist entry but no downloaded media: the placeholder cover shows.
            media: GameMedia::default(),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "1yemoaI1IAJ2LKGE",
            system_id: "dreamcast",
            relative_path: "dreamcast/Jet Set Radio (USA).gdi",
            title: "Jet Set Radio",
            tags: &["USA"],
            playtime: 260,
            last_played: Some(24.0),
            play_count: 7,
            meta: MetaInput {
                desc: "Inline-skating graffiti crews tag Tokyo-to while the police escalate \
                    from tear gas to helicopters. Cel-shaded before anyone had a name for \
                    it, with a Hideki Naganuma soundtrack that is still the point.",
                short: "Sega's cel-shaded skating-and-graffiti classic.",
                released: "2000-06-29",
                dev: &["Smilebit"],
                publ: &["Sega"],
                genres: &["Action", "Platformer"],
                rating: Some(94.0),
                players: Some("1"),
                hltb: Some([7.0, 9.0, 15.0]),
                sources: sources(&[("screenscraper", "1200"), ("esde", "Jet Set Radio (USA)")]),
                ..Default::default()
            },
            media: steam_art(205950, None),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "KG6gxPiKNa1qCqIz",
            system_id: "genesis",
            relative_path: "genesis/Sonic the Hedgehog 2 (World).md",
            title: "Sonic the Hedgehog 2",
            tags: &["World"],
            playtime: 150,
            last_played: Some(22.0),
            play_count: 9,
            meta: MetaInput {
                desc: "Tails joins Sonic for a faster, bigger sequel: the spin dash, \
                    Chemical Plant, Casino Night and the Death Egg. Still the Genesis \
                    game most people picture when they hear the name of the console.",
                short: "The Genesis sequel that introduced Tails and the spin dash.",
                released: "1992-11-24",
                dev: &["Sonic Team", "Sega Technical Institute"],
                publ: &["Sega"],
                genres: &["Platformer"],
                rating: Some(87.0),
                players: Some("1-2"),
                hltb: Some([3.0, 4.0, 7.0]),
                sources: sources(&[
                    ("screenscraper", "1240"),
                    ("esde", "Sonic the Hedgehog 2 (World)"),
                ]),
                ..Default::default()
            },
            media: steam_art(1794960, None),
            ..Default::default()
        }),
        rom(RomSeed {
            hash: "1VlZVcvIOO_VB5eP",
            system_id: "arcade",
            relative_path: "arcade/mslug.zip",
            title: "Metal Slug",
            tags: &[],
            playtime: 95,
            last_played: Some(14.0),
            play_count: 12,
            meta: MetaInput {
                desc: "Nazca's run-and-gun that turned hand-drawn sprite animation into a \
                    genre benchmark: six missions, one tank, and an endless supply of \
                    POWs to rescue.",
                short: "The arcade run-and-gun with the best-animated explosions of 1996.",
                released: "1996-04-19",
                dev: &["Nazca Corporation"],
                publ: &["SNK"],
                genres: &["Run and Gun", "Shooter"],
                rating: Some(85.0),
                players: Some("1-2"),
                hltb: Some([1.0, 1.5, 2.5]),
                sources: sources(&[("screenscraper", "7120"), ("esde", "mslug")]),
                ..Default::default()
            },
            media: steam_art(366250, None),
            ..Default::default()
        }),
    ]
});

/// Fresh copies of the sample games (callers mutate their copy freely).
pub fn sample_games() -> Vec<Game> {
    STEAM_GAMES
        .iter()
        .chain(STORE_GAMES.iter())
        .chain(ROM_GAMES.iter())
        .cloned()
        .map(build_game)
        .collect()
}

/// A generated library of `count` games (the `screen=library-large` capture, which exercises the Library grid's
/// windowing): the visible sample games repeated with distinct ids and numbered titles, the same art (so the browser
/// caches ~30 images, not hundreds), and varied install state, play time and dates so every sort order shuffles them.
pub fn large_library(count: usize) -> Vec<Game> {
    let mut samples = sample_games();
    samples.retain(|g| !g.hidden);
    (0..count)
        .map(|i| {
            let mut game = samples[i % samples.len()].clone();
            let copy = i / samples.len() + 1;
            game.id = format!("{}:gen{i}", game.id);
            game.external_id = format!("{}-{i}", game.external_id);
            if copy > 1 {
                game.title = format!("{} {copy}", game.title);
                game.sort_title = sort_title(&game.title);
            }
            game.favorite = false;
            game.installed = i % 5 != 4;
            game.added_at = days_ago((i % 400) as f64);
            game.playtime_minutes = ((i * 37) % 3000) as i64;
            game.play_count = if game.playtime_minutes == 0 {
                0
            } else {
                1 + (i % 7) as i64
            };
            game.last_played = (i % 3 == 0).then(|| days_ago((i % 90) as f64));
            game
        })
        .collect()
}

/// Platform rows for the sources and systems present in `games`, as the providers would have registered them.
pub fn platforms_for(games: &[Game]) -> Vec<Platform> {
    let mut platforms: IndexMap<String, Platform> = IndexMap::new();
    let mut systems: Vec<String> = Vec::new();
    for g in games {
        let platform = match g.source.as_store() {
            Some(store) => &STORE_PLATFORMS[&store],
            None if g.source == SourceId::Manual => &*PC_PLATFORM,
            None => {
                systems.push(g.platform_id.clone());
                continue;
            }
        };
        platforms.insert(platform.id.clone(), platform.clone());
    }
    for p in system_platforms(&systems) {
        platforms.insert(p.id.clone(), p);
    }
    let mut list: Vec<Platform> = platforms.into_values().collect();
    list.sort_by(|a, b| {
        a.sort_order
            .cmp(&b.sort_order)
            .then_with(|| locale_compare(&a.name, &b.name))
    });
    list
}
