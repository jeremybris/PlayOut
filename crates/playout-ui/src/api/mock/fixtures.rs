//! Derived, deterministic sample data: play sessions, achievement lists, metadata search candidates and the games a
//! scan can "discover". Randomness comes from a seeded generator keyed by game id so screenshots never change.

use std::sync::LazyLock;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexMap;
use playout_shared::platforms::{PC_PLATFORM, STORE_PLATFORMS};
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider, Game,
    GameMedia, GameMetadata, GameMetadataAchievements, GameMetadataHltb, GameMetadataLinks,
    GameMetadataStatus, LaunchSpec, MetadataCandidate, PlaySession, ScraperId, SourceId,
    StoreSourceId, TrackingSpec,
};
use regex::{Captures, Regex};
use serde_json::json;

use super::art::{steam_art, steam_store_url};
use super::data::{build_game, days_ago, extra, strings, Seed, ROMS_ROOT};
use super::systems::MOCK_SYSTEMS;

// ---------------------------------------------------------------------------
// JavaScript's Date and Math
// ---------------------------------------------------------------------------

const DAY_MS: i64 = 86_400_000;

/// `Date.parse`.
use playout_shared::js_date::date_parse_ms as parse_ms;

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

// ---------------------------------------------------------------------------
// Seeded randomness
// ---------------------------------------------------------------------------

/// FNV-1a 32-bit hash of a string (of its UTF-16 units, as in JavaScript).
pub fn hash32(input: &str) -> u32 {
    input.encode_utf16().fold(0x811c_9dc5, |h: u32, unit| {
        (h ^ u32::from(unit)).wrapping_mul(0x0100_0193)
    })
}

/// mulberry32: a tiny seeded PRNG returning floats in [0, 1).
pub fn seeded_random(seed: &str) -> impl FnMut() -> f64 {
    let mut a = hash32(seed);
    move || {
        a = a.wrapping_add(0x6d2b_79f5);
        let mut t = a;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
}

/// Short id in the style of the core's util ids new_id(): `${prefix}_` + 10 base64url characters.
pub fn short_id(prefix: &str, seed: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut rnd = seeded_random(seed);
    let out: String = (0..10)
        .map(|_| char::from(ALPHABET[(rnd() * ALPHABET.len() as f64) as usize]))
        .collect();
    format!("{prefix}_{out}")
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

/// Up to five past sessions per played game, the most recent one starting at `last_played`, oldest first.
pub fn sample_sessions(games: &[Game]) -> Vec<PlaySession> {
    let mut sessions: Vec<PlaySession> = Vec::new();
    for g in games {
        if g.play_count == 0 || g.playtime_minutes == 0 {
            continue;
        }
        // PORT-NOTE: the original threw on a `lastPlayed` that is no date; such a game has no sessions here.
        let Some(mut start) = g.last_played.as_deref().and_then(parse_ms) else {
            continue;
        };
        let mut rnd = seeded_random(&g.id);
        let count = g.play_count.min(5);
        let average = g.playtime_minutes as f64 / g.play_count as f64;
        for i in 0..count {
            let minutes = js_round(average * (0.5 + rnd())).max(1);
            sessions.push(PlaySession {
                id: short_id("s", &format!("{}:{i}", g.id)),
                game_id: g.id.clone(),
                started_at: iso(start),
                ended_at: Some(iso(start + minutes * 60_000)),
                minutes,
                ..Default::default()
            });
            // Earlier sessions are one to five days apart.
            start -= js_round((1.0 + rnd() * 4.0) * DAY_MS as f64);
        }
    }
    // ISO timestamps of one format: byte order is localeCompare's order.
    sessions.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    sessions
}

// ---------------------------------------------------------------------------
// Achievements
// ---------------------------------------------------------------------------

struct AchievementTemplate {
    name: &'static str,
    description: &'static str,
    hidden: bool,
}

const fn template(name: &'static str, description: &'static str) -> AchievementTemplate {
    AchievementTemplate {
        name,
        description,
        hidden: false,
    }
}

const ACHIEVEMENT_TEMPLATES: &[AchievementTemplate] = &[
    template("First Steps", "Finish the opening chapter."),
    template("Getting Serious", "Reach the second area."),
    template("Collector", "Find 25 collectibles."),
    template("Untouchable", "Clear a stage without taking damage."),
    template("Speedrunner", "Finish a stage in under five minutes."),
    template("Boss Rush", "Defeat three bosses in one session."),
    template("Treasure Hunter", "Open every chest in a region."),
    template("Night Owl", "Play between midnight and 4 AM."),
    template("Marathon", "Play for ten hours in total."),
    AchievementTemplate {
        name: "Secret Ending",
        description: "Discover the hidden ending.",
        hidden: true,
    },
    template("Perfectionist", "Earn an S rank on any stage."),
    template("Legend", "Finish the game on the hardest difficulty."),
];

/// A 12-entry achievement list consistent with the game's unlocked/total counts, or None when it has none.
pub fn sample_achievements(game: &Game, sessions: &[PlaySession]) -> Option<AchievementsInfo> {
    let counts = game.metadata.achievements.as_ref()?;
    let size = ACHIEVEMENT_TEMPLATES.len();
    let share = counts.unlocked as f64 / counts.total.max(1) as f64;
    let unlocked_in_list = js_round(share * size as f64).min(size as i64);
    let played: Vec<&str> = sessions
        .iter()
        .filter(|s| s.game_id == game.id)
        .map(|s| s.started_at.as_str())
        .collect();
    let fallback = game.last_played.as_deref().unwrap_or(&game.added_at);
    let list = ACHIEVEMENT_TEMPLATES
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let unlocked = (i as i64) < unlocked_in_list;
            let unlocked_at = || {
                played
                    .get(i % played.len().max(1))
                    .copied()
                    .unwrap_or(fallback)
                    .to_string()
            };
            AchievementsInfoListItem {
                id: format!(
                    "ACH_{:02}_{}",
                    i + 1,
                    t.name.to_uppercase().replace(' ', "_")
                ),
                name: t.name.to_string(),
                description: (!t.hidden || unlocked).then(|| t.description.to_string()),
                unlocked,
                unlocked_at: unlocked.then(unlocked_at),
                hidden: t.hidden.then_some(true),
                ..Default::default()
            }
        })
        .collect();
    Some(AchievementsInfo {
        total: counts.total,
        unlocked: counts.unlocked,
        list,
        ..Default::default()
    })
}

struct RecompAchievement {
    name: &'static str,
    description: &'static str,
    gamerscore: i64,
    secret: bool,
}

const fn recomp(
    name: &'static str,
    description: &'static str,
    gamerscore: i64,
) -> RecompAchievement {
    RecompAchievement {
        name,
        description,
        gamerscore,
        secret: false,
    }
}

const RECOMP_ACHIEVEMENTS: &[RecompAchievement] = &[
    recomp("Revenge Rookie", "Win your first race.", 10),
    recomp("Traffic Checker", "Check 50 cars into the traffic.", 15),
    recomp("Takedown Artist", "Earn 100 takedowns.", 25),
    recomp("Crash Course", "Score 1,000,000 in Crash mode.", 20),
    recomp("Burnout Chain", "Chain four burnouts in one race.", 30),
    recomp(
        "Road Rage",
        "Finish a Road Rage event with 20 takedowns.",
        25,
    ),
    RecompAchievement {
        name: "Elite License",
        description: "Reach the Elite rank.",
        gamerscore: 50,
        secret: true,
    },
    recomp("Perfect Run", "Earn a gold medal on every event.", 75),
];

/// An Xbox 360 recompilation's achievements as the core reads them (recomp achievements): the game's own list with
/// gamerscore, three unlocked with the dates the unlock file gives, a secret one still locked.
pub fn sample_recomp_achievements(game: &Game) -> AchievementsInfo {
    const UNLOCKED_COUNT: i64 = 3;
    let fallback = game.last_played.as_deref().unwrap_or(&game.added_at);
    let last = parse_ms(fallback);
    let mut points = AchievementsInfoPoints::default();
    let list: Vec<AchievementsInfoListItem> = RECOMP_ACHIEVEMENTS
        .iter()
        .zip(0i64..)
        .map(|(a, i)| {
            let unlocked = i < UNLOCKED_COUNT;
            points.total += a.gamerscore;
            if unlocked {
                points.earned += a.gamerscore;
            }
            AchievementsInfoListItem {
                id: (i + 1).to_string(),
                name: a.name.to_string(),
                description: Some(a.description.to_string()),
                unlocked,
                // PORT-NOTE: the original threw when the game's date could not be read; here the unlock has no date.
                unlocked_at: last
                    .filter(|_| unlocked)
                    .map(|last| iso(last - (UNLOCKED_COUNT - i) * DAY_MS)),
                hidden: a.secret.then_some(true),
                points: Some(a.gamerscore),
                ..Default::default()
            }
        })
        .collect();
    AchievementsInfo {
        provider: Some(AchievementsProvider::Recomp),
        total: list.len() as i64,
        unlocked: UNLOCKED_COUNT,
        points: Some(points),
        url: None,
        list,
    }
}

// ---------------------------------------------------------------------------
// Metadata search
// ---------------------------------------------------------------------------

/// JS `\b` is an ASCII word boundary, also with the `u` flag.
static WORD_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)\p{L}").expect("static regex"));

fn title_case(text: &str) -> String {
    WORD_START
        .replace_all(text, |c: &Captures| c[0].to_uppercase())
        .into_owned()
}

/// What JavaScript's `trim()` strips: also a byte order mark, but not U+0085.
fn is_js_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// Four plausible candidates for a search query, one per text scraper.
pub fn sample_candidates(game: &Game, query: &str) -> Vec<MetadataCandidate> {
    let query = query.trim_matches(is_js_space);
    let base = title_case(if query.is_empty() { &game.title } else { query });
    let year = game
        .metadata
        .release_date
        .as_deref()
        .and_then(|date| {
            let digits: String = date.chars().take(4).collect();
            digits.trim().parse::<i64>().ok()
        })
        .filter(|year| *year != 0)
        .unwrap_or(2015);
    let seed = hash32(&format!("{}:{base}", game.id));
    let system = MOCK_SYSTEMS.iter().find(|s| s.id == game.platform_id);
    let platform = system.map_or("PC", |s| s.name.as_str());
    let igdb_platform = system.map_or("PC (Microsoft Windows)", |s| s.name.as_str());
    let candidate = |scraper: ScraperId,
                     external_id: u32,
                     title: String,
                     release_date: String,
                     platform: &str| MetadataCandidate {
        scraper,
        external_id: external_id.to_string(),
        title,
        by_id: None,
        alt_titles: None,
        release_date: Some(release_date),
        platform: Some(platform.to_string()),
        platform_ids: None,
        cover: None,
    };
    vec![
        MetadataCandidate {
            cover: game.media.cover.clone(),
            ..candidate(
                ScraperId::Steamgriddb,
                5000 + seed % 90_000,
                base.clone(),
                year.to_string(),
                platform,
            )
        },
        candidate(
            ScraperId::Igdb,
            1000 + (seed >> 8) % 250_000,
            base.clone(),
            format!("{year}-01-01"),
            igdb_platform,
        ),
        candidate(
            ScraperId::Screenscraper,
            100 + (seed >> 16) % 90_000,
            format!("{base} (USA)"),
            year.to_string(),
            platform,
        ),
        candidate(
            ScraperId::Thegamesdb,
            10 + (seed >> 20) % 9_000,
            format!("{base}: Definitive Edition"),
            (year + 2).to_string(),
            platform,
        ),
    ]
}

// ---------------------------------------------------------------------------
// Games a scan can discover
// ---------------------------------------------------------------------------

/// `Discoverable.scrape`: what a metadata scrape finds for a game.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverableScrape {
    pub metadata: GameMetadata,
    pub media: GameMedia,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Discoverable {
    pub game: Game,
    /// What the metadata scrape later fills in (the game is inserted bare, like a real first scan).
    pub scrape: Option<DiscoverableScrape>,
}

fn scraped_meta(m: GameMetadata) -> GameMetadata {
    GameMetadata {
        updated_at: Some(days_ago(0.0)),
        ..m
    }
}

fn text(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn hltb(main: f64, extra: f64, completionist: f64) -> Option<GameMetadataHltb> {
    Some(GameMetadataHltb {
        main: Some(main),
        extra: Some(extra),
        completionist: Some(completionist),
        ..Default::default()
    })
}

fn none_unlocked(total: i64) -> Option<GameMetadataAchievements> {
    Some(GameMetadataAchievements {
        unlocked: 0,
        total,
        updated_at: days_ago(0.0),
    })
}

fn links(store: &str, website: Option<&str>) -> Option<GameMetadataLinks> {
    Some(GameMetadataLinks {
        store: text(store),
        website: website.map(str::to_string),
    })
}

fn sources(entries: &[(&str, &str)]) -> Option<IndexMap<String, String>> {
    Some(
        entries
            .iter()
            .map(|(provider, id)| (provider.to_string(), id.to_string()))
            .collect(),
    )
}

fn uri(uri: &str) -> LaunchSpec {
    LaunchSpec::Uri {
        uri: uri.to_string(),
    }
}

fn in_dir(dir: &str) -> TrackingSpec {
    TrackingSpec::InstallDir {
        install_dir: dir.to_string(),
    }
}

/// What every game a scan just found has in common: never played, added now, no metadata yet.
fn found(source: SourceId, external_id: &str, platform_id: &str, title: &str) -> Seed {
    Seed {
        source,
        external_id: external_id.to_string(),
        platform_id: platform_id.to_string(),
        title: title.to_string(),
        playtime: 0,
        play_count: 0,
        added: 0.0,
        metadata: GameMetadata::default(),
        media: GameMedia::default(),
        metadata_status: Some(GameMetadataStatus::None),
        ..Default::default()
    }
}

/// One not-yet-scanned game per source; a scan adds it to the first source it covers.
pub fn discoverable_games() -> IndexMap<SourceId, Discoverable> {
    let steam_dir = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Vampire Survivors";
    let epic_dir = "C:\\Program Files\\Epic Games\\FallGuys";
    let gog_dir = "C:\\Program Files (x86)\\GOG Galaxy\\Games\\Cuphead";
    let ea_dir = "C:\\Program Files\\EA Games\\Apex";
    let ubi_dir = "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\Far Cry 6";
    let rom_path = format!("{ROMS_ROOT}\\snes\\Super Metroid (Japan, USA) (En,Ja).sfc");
    IndexMap::from([
        (
            SourceId::Steam,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text(steam_dir),
                    launch: uri("steam://rungameid/1794680"),
                    tracking: in_dir(steam_dir),
                    store_playtime: Some(1460),
                    last_played: Some(32.0),
                    // Steam's library cache already holds the art, so the scan delivers it immediately.
                    media: steam_art(1794680, None),
                    extra: extra(json!({ "appid": 1794680 })),
                    ..found(SourceId::Steam, "1794680", "steam", "Vampire Survivors")
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "Survive waves of monsters in a gothic field while your weapons fire by themselves and your only job is to walk. Thirty minutes per run, hundreds of unlocks, and the start of a whole genre.",
                        ),
                        short_description: text(
                            "The auto-shooter that started the survivors-like genre.",
                        ),
                        release_date: text("2022-10-20"),
                        developers: Some(strings(&["poncle"])),
                        publishers: Some(strings(&["poncle"])),
                        genres: Some(strings(&["Action", "Roguelike", "Casual"])),
                        rating: Some(86.0),
                        players: text("1-4"),
                        hltb: hltb(14.5, 52.0, 93.0),
                        achievements: none_unlocked(243),
                        links: links(&steam_store_url(1794680), Some("https://poncle.games/")),
                        sources: sources(&[("steam", "1794680"), ("steamgriddb", "5258160")]),
                        ..Default::default()
                    }),
                    media: steam_art(1794680, None),
                }),
            },
        ),
        (
            SourceId::Epic,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text(epic_dir),
                    launch: uri(
                        "com.epicgames.launcher://apps/0a2d9f6403244d12969e11da6713137b?action=launch&silent=true",
                    ),
                    tracking: in_dir(epic_dir),
                    extra: extra(json!({
                        "appName": "0a2d9f6403244d12969e11da6713137b",
                        "namespace": "50118b7f954e450f8823df1614b24e80"
                    })),
                    ..found(
                        SourceId::Epic,
                        "0a2d9f6403244d12969e11da6713137b",
                        "epic",
                        "Fall Guys",
                    )
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "Sixty jellybeans enter an obstacle-course game show and one leaves with the crown. Rounds are short, physics are silly, and the queue to play again is instant.",
                        ),
                        short_description: text(
                            "Free-to-play battle-royale game show for clumsy beans.",
                        ),
                        release_date: text("2020-08-04"),
                        developers: Some(strings(&["Mediatonic"])),
                        publishers: Some(strings(&["Epic Games"])),
                        genres: Some(strings(&["Party", "Platformer", "Multiplayer"])),
                        rating: Some(80.0),
                        players: text("1-60 online"),
                        links: links("https://store.epicgames.com/en-US/p/fall-guys", None),
                        sources: sources(&[("steamgriddb", "5250622"), ("igdb", "125174")]),
                        ..Default::default()
                    }),
                    media: steam_art(1097150, None),
                }),
            },
        ),
        (
            SourceId::Gog,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text(gog_dir),
                    exe_path: Some(format!("{gog_dir}\\Cuphead.exe")),
                    launch: LaunchSpec::Exec {
                        file: format!("{gog_dir}\\Cuphead.exe"),
                        args: Vec::new(),
                        cwd: text(gog_dir),
                    },
                    tracking: in_dir(gog_dir),
                    extra: extra(json!({ "productId": 1660502169 })),
                    ..found(SourceId::Gog, "1660502169", "gog", "Cuphead")
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "A run-and-gun built almost entirely from boss fights, hand-animated in the style of 1930s cartoons. Cuphead and Mugman owe the devil their souls and collect debts to pay him back.",
                        ),
                        short_description: text("Boss-rush run-and-gun drawn like a 1930s cartoon."),
                        release_date: text("2017-09-29"),
                        developers: Some(strings(&["Studio MDHR"])),
                        publishers: Some(strings(&["Studio MDHR"])),
                        genres: Some(strings(&["Run and Gun", "Platformer", "Action"])),
                        rating: Some(88.0),
                        players: text("1-2"),
                        hltb: hltb(11.0, 15.0, 25.5),
                        achievements: none_unlocked(42),
                        links: links("https://www.gog.com/game/cuphead", None),
                        sources: sources(&[("gog", "1660502169"), ("steamgriddb", "5235")]),
                        ..Default::default()
                    }),
                    media: steam_art(268910, None),
                }),
            },
        ),
        (
            SourceId::Ea,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text(ea_dir),
                    launch: uri(
                        "origin2://game/launch?offerIds=Origin.OFR.50.0002694&autoDownload=1",
                    ),
                    tracking: in_dir(ea_dir),
                    extra: extra(json!({ "offerId": "Origin.OFR.50.0002694" })),
                    ..found(SourceId::Ea, "Origin.OFR.50.0002694", "ea", "Apex Legends")
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "Respawn's squad-based battle royale with the Titanfall movement and a roster of Legends whose abilities decide how a fight goes. Free to play, cross-platform, and still fast.",
                        ),
                        short_description: text(
                            "Free-to-play hero battle royale with Titanfall movement.",
                        ),
                        release_date: text("2019-02-04"),
                        developers: Some(strings(&["Respawn Entertainment"])),
                        publishers: Some(strings(&["Electronic Arts"])),
                        genres: Some(strings(&["Battle Royale", "Shooter", "Multiplayer"])),
                        rating: Some(88.0),
                        players: text("1-3 online"),
                        links: links("https://www.ea.com/games/apex-legends", None),
                        sources: sources(&[("steamgriddb", "5250"), ("igdb", "114795")]),
                        ..Default::default()
                    }),
                    media: steam_art(1172470, None),
                }),
            },
        ),
        (
            SourceId::Battlenet,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text("C:\\Program Files (x86)\\Hearthstone"),
                    exe_path: text("C:\\Program Files (x86)\\Hearthstone\\Hearthstone.exe"),
                    launch: LaunchSpec::Exec {
                        file: "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe".to_string(),
                        args: strings(&["--exec=launch WTCG"]),
                        cwd: None,
                    },
                    tracking: TrackingSpec::Process {
                        process_names: strings(&["Hearthstone"]),
                    },
                    extra: extra(json!({ "productCode": "WTCG" })),
                    ..found(SourceId::Battlenet, "WTCG", "battlenet", "Hearthstone")
                }),
                // Not on Steam and no SteamGridDB key configured on the mock machine: the scrape finds nothing.
                scrape: None,
            },
        ),
        (
            SourceId::Ubisoft,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text(ubi_dir),
                    launch: uri("uplay://launch/5266/0"),
                    tracking: in_dir(ubi_dir),
                    extra: extra(json!({ "ubisoftId": 5266 })),
                    ..found(SourceId::Ubisoft, "5266", "ubisoft", "Far Cry 6")
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "Fight a guerrilla war against Antón Castillo across the island nation of Yara, with improvised weapons, a wheelchair-bound dachshund as a companion and a backpack that fires rockets.",
                        ),
                        short_description: text(
                            "Open-world guerrilla shooter on a Caribbean island under a dictator.",
                        ),
                        release_date: text("2021-10-07"),
                        developers: Some(strings(&["Ubisoft Toronto"])),
                        publishers: Some(strings(&["Ubisoft"])),
                        genres: Some(strings(&["Shooter", "Open World", "Action"])),
                        rating: Some(73.0),
                        players: text("1-2"),
                        hltb: hltb(23.0, 44.0, 65.0),
                        links: links(
                            "https://store.ubisoft.com/us/far-cry-6/5f3e3f6a5cdf9a1d7c0a8b20.html",
                            None,
                        ),
                        sources: sources(&[("steamgriddb", "5253287"), ("igdb", "135400")]),
                        ..Default::default()
                    }),
                    media: steam_art(2369390, None),
                }),
            },
        ),
        (
            SourceId::Xbox,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text("C:\\XboxGames\\Sea of Thieves\\Content"),
                    launch: LaunchSpec::Uwp {
                        aumid: "Microsoft.SeaofThieves_8wekyb3d8bbwe!App".to_string(),
                    },
                    tracking: TrackingSpec::Uwp {
                        package_family_name: "Microsoft.SeaofThieves_8wekyb3d8bbwe".to_string(),
                    },
                    extra: extra(json!({ "storeId": "9P2N57MC619K" })),
                    ..found(
                        SourceId::Xbox,
                        "Microsoft.SeaofThieves_8wekyb3d8bbwe",
                        &STORE_PLATFORMS[&StoreSourceId::Xbox].id,
                        "Sea of Thieves",
                    )
                }),
                scrape: Some(DiscoverableScrape {
                    metadata: scraped_meta(GameMetadata {
                        description: text(
                            "Crew a galleon with friends, chase treasure maps, fight skeletons and other players, and try to get the loot back to an outpost before someone sinks you. The ship only sails if everyone pulls together.",
                        ),
                        short_description: text(
                            "Shared-world pirate adventure built for crews of friends.",
                        ),
                        release_date: text("2018-03-20"),
                        developers: Some(strings(&["Rare"])),
                        publishers: Some(strings(&["Xbox Game Studios"])),
                        genres: Some(strings(&["Adventure", "Multiplayer", "Open World"])),
                        rating: Some(69.0),
                        players: text("1-4 online"),
                        links: links(
                            "https://www.xbox.com/en-US/games/store/sea-of-thieves/9P2N57MC619K",
                            None,
                        ),
                        sources: sources(&[("steamgriddb", "5241"), ("igdb", "26758")]),
                        ..Default::default()
                    }),
                    media: steam_art(1172620, None),
                }),
            },
        ),
        (
            SourceId::Manual,
            Discoverable {
                game: build_game(Seed {
                    install_dir: text("C:\\Games\\Noita"),
                    exe_path: text("C:\\Games\\Noita\\noita.exe"),
                    launch: LaunchSpec::Exec {
                        file: "C:\\Games\\Noita\\noita.exe".to_string(),
                        args: Vec::new(),
                        cwd: text("C:\\Games\\Noita"),
                    },
                    tracking: TrackingSpec::Spawned,
                    ..found(
                        SourceId::Manual,
                        "c:/games/noita/noita.exe",
                        &PC_PLATFORM.id,
                        "Noita",
                    )
                }),
                scrape: Some(noita_scrape()),
            },
        ),
        (
            SourceId::Rom,
            Discoverable {
                game: build_game(Seed {
                    // rom:snes:<16-char base64url sha1 of "snes/Super Metroid (Japan, USA) (En,Ja).sfc">
                    id: text("rom:snes:duL23Zg-wXKHHxmW"),
                    rom_path: Some(rom_path.clone()),
                    launch: LaunchSpec::Emulator {
                        system_id: "snes".to_string(),
                        rom_path,
                        emulator_id: None,
                    },
                    tracking: TrackingSpec::Spawned,
                    extra: extra(json!({ "tags": "Japan, USA, En,Ja" })),
                    ..found(
                        SourceId::Rom,
                        "snes/Super Metroid (Japan, USA) (En,Ja).sfc",
                        "snes",
                        "Super Metroid",
                    )
                }),
                // ScreenScraper credentials are not configured on the mock machine.
                scrape: None,
            },
        ),
    ])
}

/// The scrape of the 'manual' discoverable game (also what [`scrape_for_title`] knows Noita by).
fn noita_scrape() -> DiscoverableScrape {
    DiscoverableScrape {
        metadata: scraped_meta(GameMetadata {
            description: text(
                "A roguelite where every pixel is physically simulated: fire spreads, acid eats through rock, and the wands you build from spell parts are just as likely to kill you as the enemies.",
            ),
            short_description: text(
                "Falling-sand roguelite with fully simulated pixels and custom wands.",
            ),
            release_date: text("2020-10-15"),
            developers: Some(strings(&["Nolla Games"])),
            publishers: Some(strings(&["Nolla Games"])),
            genres: Some(strings(&["Roguelike", "Action", "Simulation"])),
            rating: Some(84.0),
            players: text("1"),
            hltb: hltb(12.0, 50.0, 140.0),
            links: links(&steam_store_url(881100), Some("https://noitagame.com/")),
            sources: sources(&[("steamgriddb", "5249"), ("igdb", "113114")]),
            ..Default::default()
        }),
        media: steam_art(881100, None),
    }
}

/// Executables that "Scan a folder for games" finds under any folder.
pub fn folder_games(folder: &str) -> Vec<Game> {
    let root = folder.trim_end_matches(['\\', '/']);
    let entries = [
        ("Noita", "noita.exe", "Noita"),
        ("Dwarf Fortress", "Dwarf Fortress.exe", "Dwarf Fortress"),
    ];
    entries
        .into_iter()
        .map(|(dir, exe, title)| {
            let dir = format!("{root}\\{dir}");
            let exe_path = format!("{dir}\\{exe}");
            let external_id = exe_path.to_lowercase().replace('\\', "/");
            build_game(Seed {
                launch: LaunchSpec::Exec {
                    file: exe_path.clone(),
                    args: Vec::new(),
                    cwd: Some(dir.clone()),
                },
                tracking: TrackingSpec::Spawned,
                install_dir: Some(dir),
                exe_path: Some(exe_path),
                ..found(SourceId::Manual, &external_id, &PC_PLATFORM.id, title)
            })
        })
        .collect()
}

/// What a later scrape fills in for games added through add_games_from_folder / add_manual_game, keyed by title.
pub fn scrape_for_title(title: &str) -> Option<DiscoverableScrape> {
    match title {
        "Noita" => Some(noita_scrape()),
        "Dwarf Fortress" => Some(DiscoverableScrape {
            metadata: scraped_meta(GameMetadata {
                description: text(
                    "Carve a fortress into a procedurally generated world with a history, then watch your dwarves build, brew, fight and lose their minds. The Steam edition finally has graphics and a mouse.",
                ),
                short_description: text(
                    "The deepest colony simulation ever made, now with tilesets.",
                ),
                release_date: text("2022-12-06"),
                developers: Some(strings(&["Bay 12 Games"])),
                publishers: Some(strings(&["Kitfox Games"])),
                genres: Some(strings(&["Simulation", "Strategy", "Colony Sim"])),
                rating: Some(93.0),
                players: text("1"),
                links: links(
                    &steam_store_url(975370),
                    Some("http://www.bay12games.com/dwarves/"),
                ),
                sources: sources(&[("steamgriddb", "5218"), ("igdb", "2000")]),
                ..Default::default()
            }),
            media: steam_art(975370, None),
        }),
        _ => None,
    }
}

// PORT-NOTE: fixtures.ts has no test file; the expected values are what the original functions return.
#[cfg(test)]
mod tests {
    use super::*;

    fn portal() -> Game {
        let mut game = build_game(found(SourceId::Steam, "620", "steam", "Portal 2"));
        game.last_played = text("2026-10-27T19:30:00.000Z");
        game.play_count = 3;
        game.playtime_minutes = 200;
        game
    }

    #[test]
    fn the_generator_gives_the_numbers_of_the_original() {
        assert_eq!(hash32(""), 2166136261);
        assert_eq!(hash32("steam:620"), 302515821);
        assert_eq!(hash32("Pokémon 😀"), 4037792107);
        let mut rnd = seeded_random("steam:620");
        assert_eq!(rnd(), 0.30731100286357105);
        assert_eq!(rnd(), 0.44806744577363133);
        assert_eq!(rnd(), 0.028392577543854713);
        assert_eq!(short_id("s", "steam:620:0"), "s_YMf3ou4GZ0");
        assert_eq!(short_id("g", "é"), "g_dH2pQsl0Ue");
    }

    #[test]
    fn sessions_are_those_of_the_original_oldest_first() {
        let sessions = sample_sessions(&[portal()]);
        let short: Vec<(&str, &str, &str, i64)> = sessions
            .iter()
            .map(|s| {
                (
                    s.id.as_str(),
                    s.started_at.as_str(),
                    s.ended_at.as_deref().unwrap(),
                    s.minutes,
                )
            })
            .collect();
        assert_eq!(
            short,
            [
                (
                    "s_qUO1I8LKWR",
                    "2026-10-21T10:14:01.583Z",
                    "2026-10-21T11:31:01.583Z",
                    77
                ),
                (
                    "s_wwcdAsvc2s",
                    "2026-10-25T00:29:07.891Z",
                    "2026-10-25T01:04:07.891Z",
                    35
                ),
                (
                    "s_YMf3ou4GZ0",
                    "2026-10-27T19:30:00.000Z",
                    "2026-10-27T20:24:00.000Z",
                    54
                ),
            ]
        );
    }

    #[test]
    fn title_case_uses_ascii_word_boundaries_like_js() {
        assert_eq!(
            title_case("the café of o'neil straße 2nd élan"),
            "The CafÉ Of O'Neil StraSSE 2nd éLan"
        );
    }

    #[test]
    fn candidates_have_the_ids_of_the_original() {
        let candidates = sample_candidates(&portal(), " portal 2 ");
        let ids: Vec<&str> = candidates.iter().map(|c| c.external_id.as_str()).collect();
        assert_eq!(ids, ["76081", "200418", "5761", "363"]);
        assert_eq!(candidates[1].release_date.as_deref(), Some("2015-01-01"));
        assert_eq!(
            candidates[1].platform.as_deref(),
            Some("PC (Microsoft Windows)")
        );
        assert_eq!(candidates[3].title, "Portal 2: Definitive Edition");
        assert_eq!(candidates[3].release_date.as_deref(), Some("2017"));
    }

    #[test]
    fn a_blank_query_searches_for_the_title_of_the_game() {
        assert_eq!(
            sample_candidates(&portal(), " \u{feff}\t")[0].title,
            "Portal 2"
        );
        assert_eq!(
            sample_candidates(&portal(), "\u{feff}half-life ")[0].title,
            "Half-Life"
        );
    }

    #[test]
    fn achievements_follow_the_counts_of_the_game() {
        let mut game = portal();
        let sessions = sample_sessions(std::slice::from_ref(&game));
        assert_eq!(sample_achievements(&game, &sessions), None);
        game.metadata.achievements = Some(GameMetadataAchievements {
            unlocked: 25,
            total: 50,
            updated_at: days_ago(0.0),
        });
        let info = sample_achievements(&game, &sessions).unwrap();
        assert_eq!((info.unlocked, info.total, info.list.len()), (25, 50, 12));
        assert_eq!(info.list.iter().filter(|a| a.unlocked).count(), 6);
        assert_eq!(info.list[1].id, "ACH_02_GETTING_SERIOUS");
        assert_eq!(
            info.list[4].unlocked_at.as_deref(),
            Some(sessions[1].started_at.as_str())
        );
        // A hidden one that is still locked keeps its description to itself.
        assert_eq!(info.list[9].hidden, Some(true));
        assert_eq!(info.list[9].description, None);
    }

    #[test]
    fn recomp_achievements_carry_gamerscore() {
        let info = sample_recomp_achievements(&portal());
        assert_eq!(
            info.points,
            Some(AchievementsInfoPoints {
                earned: 50,
                total: 250
            })
        );
        assert_eq!((info.unlocked, info.total), (3, 8));
        assert_eq!(
            info.list[0].unlocked_at.as_deref(),
            Some("2026-10-24T19:30:00.000Z")
        );
        assert_eq!(info.list[3].unlocked_at, None);
    }

    #[test]
    fn every_source_has_a_game_to_discover() {
        let games = discoverable_games();
        assert!(games.keys().eq(SourceId::ALL.iter()));
        assert!(games.iter().all(|(id, d)| d.game.source == *id
            && d.game.metadata_status == GameMetadataStatus::None
            && d.game.metadata.updated_at.is_none()));
        assert_eq!(games[&SourceId::Xbox].game.platform_id, "xbox-pc");
        assert_eq!(games[&SourceId::Manual].scrape, scrape_for_title("Noita"));
    }

    #[test]
    fn a_folder_scan_ignores_trailing_slashes() {
        let games = folder_games("D:\\Games\\/");
        assert_eq!(
            games[1].id,
            "manual:d:/games/dwarf fortress/dwarf fortress.exe"
        );
        assert_eq!(
            games[1].exe_path.as_deref(),
            Some("D:\\Games\\Dwarf Fortress\\Dwarf Fortress.exe")
        );
        assert!(scrape_for_title(&games[1].title).is_some());
        assert!(scrape_for_title("Celeste").is_none());
    }
}
