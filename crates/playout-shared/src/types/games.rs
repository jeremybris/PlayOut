// Games: the "Games" section of src/shared/types.ts (part of `crate::types`, see types.rs).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::GameLaunchUserData;
use super::{
    deserialize_known, deserialize_some, js_num, string_enum, LaunchOption, LaunchSpec, Platform,
    RemoteGameInfo, SourceId, TrackingSpec,
};
use crate::metadata_edit::MetadataEdit;
use crate::overlay::PowerChoice;

/// One screenshot of a Steam store page: the store's thumbnail (about 600 px wide) and full-size image.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamScreenshot {
    pub thumbnail: String,
    pub full: String,
    /// The thumbnail saved on this PC (media:// URL), once the background pass has downloaded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
    /// Not downloaded again until the list is refreshed: Steam's CDN answered that the thumbnail does not exist, or
    /// it failed three passes in a row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<bool>,
    /// Passes in which the thumbnail failed to download (network, 5xx, 403); the third marks it `missing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failures: Option<i64>,
}

/// The background download of Steam games' store screenshots: `done` of `total` games, `current` the one being
/// downloaded. total 0 = no pass runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotsProgress {
    pub done: i64,
    pub total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

/// `GameMetadata.nameMatchChecked`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataNameMatchChecked {
    pub rules: i64,
    pub sources: Vec<String>,
}

/// `GameMetadata.rematchTried`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataRematchTried {
    pub at: String,
    pub count: i64,
}

/// `GameMetadata.scrapeMissed`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataScrapeMissed {
    pub at: String,
    pub count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<i64>,
}

/// `GameMetadata.coverMissing`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataCoverMissing {
    pub at: String,
    pub count: i64,
}

/// `GameMetadata.hltb`: HowLongToBeat hours. `solo`: HLTB's "Solo" time, for a game HLTB shows that way
/// (`combined`: its play styles combined, no Main Story box) or one without a Main Story time. `combined` absent:
/// looked up before PlayOut read Solo times (looked up again once).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataHltb {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub main: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub extra: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub completionist: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub solo: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined: Option<bool>,
    /// Looked up and HLTB has no match (no times above): asked again after a month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at: Option<String>,
    /// The matching rules it was found or recorded by (the metadata service's HLTB_MATCH_RULES; absent = 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// `GameMetadata.localPlayers`: how many players the game takes, from the LaunchBox Games Database: `max` = its
/// MaxPlayers, `coop` = cooperative play, `launchboxId` = the LaunchBox entry. `max` absent with `missedAt`: no
/// LaunchBox entry with a count (a game that had one and lost its match).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataLocalPlayers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coop: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launchbox_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at: Option<String>,
}

/// `GameMetadata.launchboxGenres`: the game's genres from the LaunchBox Games Database, for ROM games only: shown
/// instead of `genres` (shared genres' game_genres), which the scrapers keep filling as the fallback for a game
/// LaunchBox has no genres for or while LaunchBox cannot be reached. `genres` absent with `missedAt`: no LaunchBox
/// entry with genres.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataLaunchboxGenres {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launchbox_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at: Option<String>,
}

string_enum! {
    /// `GameMetadata.reviewScore.source`.
    GameMetadataReviewScoreSource {
        Steam => "steam",
        Igdb => "igdb",
        Gmr => "gmr",
    }
}

/// `GameMetadata.reviewScore`: the game's review score: Steam's user reviews (`source` 'steam': `score` = percent
/// positive, `count` = reviews, `label` = Steam's wording, "Very Positive"), else IGDB's user rating (`source`
/// 'igdb': `score` 0-100, `count` = ratings; needs the IGDB credentials of Settings > Metadata). A ROM game takes
/// Game Mag Ratings' Final Score first (`source` 'gmr': `score` 0-100, the average and median of period magazine
/// reviews, `count` = magazine reviews counted), IGDB's rating when GMR has none. `steamAppId` / `igdbId` /
/// `gmrUvlId`: where it is from. `score` absent with `missedAt`: none has one; asked again after a month. A Steam
/// score is read again after a month; an IGDB or GMR score stays as it is until the game's Refresh or "Refresh all
/// metadata" (an IGDB score is shared with the paired PCs that have none). Kept apart from `rating`, which the text
/// scrapers own (Metacritic, critic scores).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataReviewScore {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<GameMetadataReviewScoreSource>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_app_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igdb_id: Option<i64>,
    /// What it was looked up by (Steam app and IGDB match, else title): when that changes, it is read again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at: Option<String>,
    /// The game's Refresh asked for its score again (ISO); served once `updatedAt` is later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_at: Option<String>,
    /// Game Mag Ratings was asked for this ROM game (ISO; a hit or a miss). Absent: not asked yet (one lookup is
    /// due, also for a game scored by IGDB before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gmr_at: Option<String>,
    /// The one GMR lookup of a game IGDB scored before GMR was used found no row: not asked again by age (only a
    /// Refresh). Other GMR misses are asked again after a month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gmr_once: Option<bool>,
    /// The uvlist.net game of a 'gmr' score (its row's first game).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gmr_uvl_id: Option<i64>,
}

string_enum! {
    /// `SteamControls.controller`.
    SteamControlsController {
        Full => "full",
        Partial => "partial",
    }
}

string_enum! {
    /// `SteamControls.vr`.
    SteamControlsVr {
        Only => "only",
        Supported => "supported",
    }
}

string_enum! {
    /// `SteamControls.touch`.
    SteamControlsTouch {
        Supported => "supported",
    }
}

string_enum! {
    /// `SteamControls.keyboard`.
    SteamControlsKeyboard {
        Full => "full",
    }
}

string_enum! {
    /// `SteamControls.lightgun`.
    SteamControlsLightgun {
        Supported => "supported",
    }
}

/// How a Steam app is played (GameMetadata.steamTags.controls).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamControls {
    pub controller: Option<SteamControlsController>,
    pub vr: Option<SteamControlsVr>,
    /// Touch screen support (Filters > Controls > Touch). Optional: no scraper sets it yet; the Edit sheet's Touch
    /// pick (a local edit or a cloud entry, MetadataEdit.controls.touch) does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch: Option<SteamControlsTouch>,
    /// Full mouse and keyboard support where it is not implied: alongside the controller, or beside touch / a light
    /// gun with no controller or VR (the Edit sheet's Mouse & Keyboard pick; MetadataEdit.controls.keyboard).
    /// Optional: no scraper sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<SteamControlsKeyboard>,
    /// Played with a light gun (Filters > Controls > Lightgun; the Edit sheet's Lightgun pick,
    /// MetadataEdit.controls.lightgun). Optional: no scraper sets it. An older PlayOut drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightgun: Option<SteamControlsLightgun>,
}

/// `GameMetadata.steamTags`: Steam's user tags ("Roguelike", "Souls-like"), strongest first (up to 20). `appId`:
/// the Steam app they are from; `title`: the title a Steam search was made by (another store's game with no Steam
/// app on record). `tags` empty with `missedAt`: no Steam app or no tags; asked again after a month. Kept apart
/// from `tags`, which the text scrapers own.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataSteamTags {
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at: Option<String>,
    /// How the Steam app is played, from the same Steam answer: `controller` full / partial controller support
    /// (Steam's controller categories 28 / 18), `vr` 'only' (needs a headset) or 'supported'. Absent: not read yet
    /// (records from before 0.1.127 are read again once). The game page's controls badge: none of them = keyboard
    /// and mouse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<SteamControls>,
    /// Steam lists Valve Anti-Cheat for the app (its feature category 8), from the same Steam answer. VAC leaves no
    /// files in the game's folder, so PeerParty reads it from here. Absent: not read yet (read again once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vac: Option<bool>,
    /// Steam lists the Steam Workshop for the app (its feature category 30), from the same Steam answer: the game
    /// page shows its Workshop link only when true. Absent: not read yet (hidden meanwhile; the game page asks Steam
    /// for it when it opens, which may store a record holding only `tags: []` and this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workshop: Option<bool>,
}

/// `GameMetadata.achievements`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataAchievements {
    pub unlocked: i64,
    pub total: i64,
    pub updated_at: String,
}

/// `GameMetadata.currentPlayers` (and `peakPlayers`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataCurrentPlayers {
    pub count: i64,
    pub updated_at: String,
}

/// `GameMetadata.peakPlayers`: the same shape as `currentPlayers`.
pub type GameMetadataPeakPlayers = GameMetadataCurrentPlayers;

/// `GameMetadata.steamScreenshots`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataSteamScreenshots {
    pub items: Vec<SteamScreenshot>,
    pub updated_at: String,
}

string_enum! {
    /// `GameMetadata.storage.how`.
    GameMetadataStorageHow {
        Steam => "steam",
        Epic => "epic",
        SteamMatch => "steam-match",
        Gog => "gog",
        Requirement => "requirement",
    }
}

/// `GameMetadata.storage`: the size of a game that is not installed. `how`: 'steam' = what the Steam client would
/// install (its depots, exact), 'epic' = what the Epic Games Launcher would install (the build manifest, exact;
/// needs the Epic sign-in), 'steam-match' = the same for the same game on Steam (another store's game, matched by
/// title; `steamAppId` names it), 'gog' = the GOG installer's size, 'requirement' = the Steam store page's disk
/// space requirement (an estimate). `bytes` absent: checked and none found. Checked again after a month.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataStorage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<GameMetadataStorageHow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_app_id: Option<i64>,
    /// Epic's manifest was asked (signed in to Epic): a Steam match is not replaced by it again within the month.
    /// Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epic_checked: Option<bool>,
    /// 'epic' with optional content (language packs, high-res textures) counted in: an upper bound, not exact.
    /// Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    /// Another source failed while this was found: asked again the next day instead of next month. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
    /// The title the Steam match was made by; a different title (an override) asks again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_key: Option<String>,
    /// 'steam' / 'steam-match': the depot rules it was worked out by (STEAM_SIZE_RULES; absent = 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_rules: Option<i64>,
    pub checked_at: String,
}

/// `GameMetadata.links`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadataLinks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
}

/// GameMetadata.recomp: the game's recompilations (the core's recomp match).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameRecompInfo {
    /// RecompTitle key ("<systemId>:<normalized game>").
    pub title_key: String,
    /// Recompilations of the game usable on Windows.
    pub count: i64,
    /// Installed entry ids among them.
    pub installed: Vec<String>,
    /// The user's chosen version, else the recommended one.
    pub preferred: String,
    /// Installed entry ids whose achievements PlayOut can read (shared recomp's recomp_achievements_supported): the
    /// game page shows them when Play starts one of these. Absent = none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achievements: Option<Vec<String>>,
    pub updated_at: String,
}

string_enum! {
    /// A difficulty level (shared difficulty DIFFICULTY_IDS, easiest first).
    DifficultyLevel {
        Story => "story",
        Easy => "easy",
        Medium => "medium",
        Hard => "hard",
        Impossible => "impossible",
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_description: Option<String>,
    /// 'YYYY-MM-DD', 'YYYY-MM' or 'YYYY'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publishers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// 0-100.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub rating: Option<f64>,
    /// Free text such as '1-2'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<String>,
    /// The version of the name-match rules (the scrapers' candidate match) the game's name-searched sources were
    /// matched or re-checked with; below the current one, the background re-check looks at the game again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_match_rules: Option<i64>,
    /// The sources already re-checked under `rules` while another did not answer (refused credentials, an outage):
    /// only the rest are asked next run. Read only while `nameMatchRules` is below `rules` (every source answered
    /// then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_match_checked: Option<GameMetadataNameMatchChecked>,
    /// The source ('igdb', 'steamgriddb') whose recorded match the one-time re-check found to be another game: the
    /// game's next scrape is forced, replacing that match's text and art, and the mark goes once a forced run in
    /// which that source answered is through. Kept in the library file so a quit before that run does not lose it.
    /// About this PC's matching: not shared with a streaming client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rematch: Option<String>,
    /// The forced run of a game carrying `rematch` did not get through (a source failed, an image did not
    /// download): when, and how many such runs in a row. The next one waits; removed with the mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rematch_tried: Option<GameMetadataRematchTried>,
    /// The scrapers found nothing for the game (`metadataStatus` 'failed'): when, and how many runs in a row. An
    /// automatic enqueue (scan, import) leaves the game alone for a while after it; removed by a run that finds
    /// something. `errors`: the last runs (that many in a row) had a scraper that did not answer, which is not
    /// counted as a miss and only holds the game back briefly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrape_missed: Option<GameMetadataScrapeMissed>,
    /// A metadata run ended without a cover (no scraped cover, no custom one), whatever the status: when, and how
    /// many such runs in a row. Automatic enqueues look for the missing art again only after a delay; Settings ›
    /// Metadata › "Refresh missing" and a newly saved art key look at once. Removed when a cover lands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_missing: Option<GameMetadataCoverMissing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hltb: Option<GameMetadataHltb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_players: Option<GameMetadataLocalPlayers>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launchbox_genres: Option<GameMetadataLaunchboxGenres>,
    /// Recompilations of the game (the core's recomp): native PC ports listed by decomp-buddy / RecompLauncher,
    /// matched by system + normalized title (PC games: by title). Present = the game page shows the UP button.
    /// `installed`: the installed entry ids; `preferred`: the user's chosen version (shared recomp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recomp: Option<GameRecompInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_score: Option<GameMetadataReviewScore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_tags: Option<GameMetadataSteamTags>,
    /// How hard the game is: the user's or the cloud's pick (MetadataEdit.difficulty), laid over the game as it
    /// leaves the core. Never stored here and nothing scrapes it; absent = Medium (shared difficulty's
    /// picked_difficulty, else DEFAULT_DIFFICULTY). A level this version does not know is no pick.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_known"
    )]
    pub difficulty: Option<DifficultyLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achievements: Option<GameMetadataAchievements>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_players: Option<GameMetadataCurrentPlayers>,
    /// Steam games: the most players ever online at once, from SteamCharts' history (Steam's API has no all-time
    /// peak). `count` 0: SteamCharts does not track the game. Read again after a day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_players: Option<GameMetadataPeakPlayers>,
    /// Steam games: the screenshots of the game's Steam store page (Steam CDN URLs, store order), shown in a row on
    /// the game page. `items` empty: Steam has none (or no store page). Fetched again after a month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_screenshots: Option<GameMetadataSteamScreenshots>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<GameMetadataStorage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<GameMetadataLinks>,
    /// Provider -> external id that was matched (e.g. { steamgriddb: '5250', igdb: '1020' }).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// Media URLs the UI can load directly: media://<gameId>/<file> for cached files (the core serves them), or
/// https:// URLs in the browser mock.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameMedia {
    /// Portrait 2:3 box art (600x900).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// Wide hero / background art (1920x620 or larger).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero: Option<String>,
    /// Transparent logo (clear logo / marquee).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshots: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

string_enum! {
    MediaKind {
        Cover => "cover",
        Hero => "hero",
        Logo => "logo",
        Icon => "icon",
        Screenshot => "screenshot",
        Video => "video",
    }
}

string_enum! {
    /// The media kinds the art pipeline (ARCHITECTURE.md 4.6 "Art pipeline") can find and download.
    ArtKind {
        Cover => "cover",
        Hero => "hero",
        Logo => "logo",
        Icon => "icon",
        Screenshot => "screenshot",
    }
}

impl From<ArtKind> for MediaKind {
    fn from(kind: ArtKind) -> Self {
        match kind {
            ArtKind::Cover => MediaKind::Cover,
            ArtKind::Hero => MediaKind::Hero,
            ArtKind::Logo => MediaKind::Logo,
            ArtKind::Icon => MediaKind::Icon,
            ArtKind::Screenshot => MediaKind::Screenshot,
        }
    }
}

impl MediaKind {
    /// The art kind this is, `None` for 'video'.
    pub fn as_art(&self) -> Option<ArtKind> {
        match self {
            MediaKind::Cover => Some(ArtKind::Cover),
            MediaKind::Hero => Some(ArtKind::Hero),
            MediaKind::Logo => Some(ArtKind::Logo),
            MediaKind::Icon => Some(ArtKind::Icon),
            MediaKind::Screenshot => Some(ArtKind::Screenshot),
            MediaKind::Video => None,
        }
    }
}

/// `Game.romRemoved`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameRomRemoved {
    pub at: String,
    pub recomp_id: String,
    pub rom_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_rom_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_size: Option<GameInstallSize>,
}

string_enum! {
    /// `Game.installSize.how`.
    GameInstallSizeHow {
        Store => "store",
        File => "file",
        Folder => "folder",
    }
}

/// `Game.installSize`: space the installed game takes. `how`: 'store' = the client's own record (Steam, Epic),
/// 'file' = the ROM file, 'folder' = the install folder added up by PlayOut. `path` is what was measured, so a moved
/// install is measured again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameInstallSize {
    pub bytes: i64,
    pub how: GameInstallSizeHow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub measured_at: String,
    /// The folder could not be added up (a shared folder, too many files, unreadable): no size to show. Only ever
    /// `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmeasurable: Option<bool>,
}

string_enum! {
    /// `Game.metadataStatus`.
    GameMetadataStatus {
        None => "none",
        Pending => "pending",
        Done => "done",
        Failed => "failed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Game {
    /// Stable id: `${source}:${externalId}` (rom: `rom:${systemId}:${hash}`).
    pub id: String,
    pub source: SourceId,
    /// Store app id, catalog item id, product code, or ROM relative path.
    pub external_id: String,
    pub platform_id: String,
    pub title: String,
    /// Title used for sorting ('The ' stripped, lowercase).
    pub sort_title: String,
    pub installed: bool,
    /// True while a signed-in store account lists the game as owned (set by `mergeOwned`, never by installed scans).
    /// An owned, not installed game is shown greyed out with an Install action; see ARCHITECTURE.md §4.8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<String>,
    /// Main executable, when known (manual games, store games with a known exe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    /// Absolute ROM path for rom games.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_path: Option<String>,
    /// A ROM game whose disc image the player moved to the Recycle Bin once its recompilation was ready (the "Delete
    /// the original" question): the card stays (art, metadata, play time, favourite) and Play / UP start the
    /// recompilation `recompId`. `romPath` is gone from the record (it is kept here only for the log and the
    /// recompilation match); nothing that works on ROM files (convert, Trim Games, emulators, Delete from this PC,
    /// texture packs, streaming downloads) acts on it. A scan that finds the file again (restored from the Recycle
    /// Bin) makes it an ordinary ROM card again, as does Restore after the recompilation's test run failed
    /// (`launchRomPath` and `installSize`: the launch's file and the measured size before, put back then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_removed: Option<GameRomRemoved>,
    pub launch: LaunchSpec,
    pub tracking: TrackingSpec,
    /// More ways to start the game, written by scans (store and folder entries; never the user's own, which live in
    /// `user.launch`). Per-PC data: never offered to paired PCs. See shared launch_options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_options: Option<Vec<LaunchOption>>,
    /// The store's own name for the default entry (GOG primary task, first Xbox Application).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_name: Option<String>,
    pub hidden: bool,
    /// The store's own client has this game hidden, as of the last sync. Kept apart from `hidden`: a game the user
    /// shows again here stays shown until the store changes its mind, and one the user hid here stays hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_by_store: Option<bool>,
    pub favorite: bool,
    /// When the user last turned `favorite` on or off (ISO, this PC's clock), here or on a paired PC whose change
    /// was taken (the favourites sync). Absent: never changed since the sync came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite_at: Option<String>,
    /// The user marked the game as completed. Absent (never `false`) when not completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<bool>,
    /// Minutes tracked by PlayOut sessions. (An old record without it, a play count or user data still loads: the
    /// library service's `?? 0` and `?? {}`.)
    #[serde(default)]
    pub playtime_minutes: i64,
    /// Minutes reported by the store (Steam localconfig), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_playtime_minutes: Option<i64>,
    /// ISO timestamp of the last session start (ours or the store's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<String>,
    #[serde(default)]
    pub play_count: i64,
    pub added_at: String,
    pub metadata: GameMetadata,
    pub media: GameMedia,
    pub metadata_status: GameMetadataStatus,
    /// Per-game user overrides (never overwritten by scans).
    #[serde(default)]
    pub user: GameUserData,
    /// Provider-specific extras (steam appid, epic namespace, gog product id, battle.net product code...): strings,
    /// numbers and booleans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<IndexMap<String, Value>>,
    /// Only on games a paired host offers and this PC does not have (Streaming; see RemoteLibrary).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteGameInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_size: Option<GameInstallSize>,
    /// The fields of the record this version does not know, as they are: written by a newer PlayOut, saved again and
    /// sent on unchanged. Never holds a field named above (it would be written twice).
    ///
    /// PORT-NOTE: a TypeScript object keeps such fields by itself; a struct needs a place for them. `metadata`,
    /// `media`, `user` (with its `launch` and `performance`) and PlaySession have one too. The records further in
    /// (hltb, installSize ...) do not: the library store keeps what it finds there (kept_parts.rs).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// `GameUserData.performance`: the game's own power profile, applied while it runs (the overlay's Power section).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameUserDataPerformance {
    pub profile: PowerChoice,
    /// Dynamic TDP's target frame rate for this game (profile 'dynamic').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_fps: Option<i64>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameUserData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_override: Option<String>,
    /// Preferred emulator id for rom games.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
    /// Custom launch arguments appended for exec launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_args: Option<String>,
    /// Launch options: added programs, renames, the remembered choice (shared launch_options).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<GameLaunchUserData>,
    /// Install size the user entered (bytes), shown instead of a measured or store size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_size: Option<i64>,
    /// User-chosen media files (absolute paths), take precedence over scraped media. Never keyed 'screenshot'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_media: Option<IndexMap<MediaKind, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Set on at most one copy of a game: when the same game is found in several stores, the library shows this
    /// copy. Absent (never `false`) when not preferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_copy: Option<bool>,
    /// The game's own power profile, applied while it runs (the overlay's Power section).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performance: Option<GameUserDataPerformance>,
    /// The game's music playlist: paths relative to the music folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist: Option<Vec<String>>,
    /// The user's own corrections of the game's metadata (the game page's Edit sheet; shared metadata_edit): laid
    /// over the scraped metadata and the cloud's when the game is shown. The title edit is `titleOverride`, never
    /// here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_edits: Option<MetadataEdit>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// `GameUserPatch.user`: every GameUserData field, each absent (`None`: left as it is), cleared (`Some(None)`, a
/// JSON `null`) or set (`Some(Some(value))`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameUserDataPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub title_override: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub emulator_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub extra_args: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub launch: Option<Option<GameLaunchUserData>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub install_size: Option<Option<i64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub custom_media: Option<Option<IndexMap<MediaKind, String>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub notes: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub preferred_copy: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub performance: Option<Option<GameUserDataPerformance>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub playlist: Option<Option<Vec<String>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub metadata_edits: Option<Option<MetadataEdit>>,
}

/// Add the fields of `before` that `unknown` does not have.
fn keep_unknown(unknown: &mut Map<String, Value>, before: Map<String, Value>) {
    for (key, value) in before {
        if !unknown.contains_key(&key) {
            unknown.insert(key, value);
        }
    }
}

impl GameUserDataPatch {
    /// Lay the patch over `user`: a set field replaces, a cleared (`null`) field removes, an absent one stays.
    /// (Port helper: the TypeScript callers spread the patch themselves.)
    ///
    /// PORT-NOTE: the screens send `launch` and `performance` whole but only the fields they know, which made the
    /// TypeScript drop the others; here a replaced record keeps the unknown fields it had.
    pub fn apply_to(&self, user: &mut GameUserData) {
        if let Some(value) = &self.title_override {
            user.title_override = value.clone();
        }
        if let Some(value) = &self.emulator_id {
            user.emulator_id = value.clone();
        }
        if let Some(value) = &self.extra_args {
            user.extra_args = value.clone();
        }
        if let Some(value) = &self.launch {
            let before = user.launch.take().map(|launch| launch.unknown);
            user.launch = value.clone();
            if let (Some(launch), Some(before)) = (&mut user.launch, before) {
                keep_unknown(&mut launch.unknown, before);
            }
        }
        if let Some(value) = &self.install_size {
            user.install_size = *value;
        }
        if let Some(value) = &self.custom_media {
            user.custom_media = value.clone();
        }
        if let Some(value) = &self.notes {
            user.notes = value.clone();
        }
        if let Some(value) = &self.preferred_copy {
            user.preferred_copy = *value;
        }
        if let Some(value) = &self.performance {
            let before = user
                .performance
                .take()
                .map(|performance| performance.unknown);
            user.performance = value.clone();
            if let (Some(performance), Some(before)) = (&mut user.performance, before) {
                keep_unknown(&mut performance.unknown, before);
            }
        }
        if let Some(value) = &self.playlist {
            user.playlist = value.clone();
        }
        if let Some(value) = &self.metadata_edits {
            user.metadata_edits = value.clone();
        }
    }
}

/// Patch the UI may apply to a game. A `null` user field clears it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameUserPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// `false` removes the flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<GameUserDataPatch>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaySession {
    pub id: String,
    pub game_id: String,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    pub minutes: i64,
    /// A session played on another PC, taken by the play time sync: the paired PC it came from (its streaming id).
    /// Absent: played on this PC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// When this PC took it from that PC (ISO, this PC's clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
    /// A session taken from another PC: the PC store whose account play time already counts it (it was played on
    /// that store's copy there). Its minutes are not in this PC's playtimeMinutes when it went to this PC's copy of
    /// that store, whose storePlaytimeMinutes counts them already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySnapshot {
    pub games: Vec<Game>,
    pub platforms: Vec<Platform>,
    pub generated_at: String,
}

string_enum! {
    /// The game page's long fields: the screens' library leaves them out (every game's description and Steam
    /// screenshot list, kept in each window's store, came to tens of MB) and the game page reads them with
    /// api.get_game_details.
    GameDetailKey {
        Description => "description",
        ShortDescription => "shortDescription",
        SteamScreenshots => "steamScreenshots",
    }
}

string_enum! {
    /// The scrapers' own bookkeeping, which no screen reads: left out of the screens' library too.
    GameBookkeepingKey {
        NameMatchRules => "nameMatchRules",
        NameMatchChecked => "nameMatchChecked",
        Rematch => "rematch",
        RematchTried => "rematchTried",
        ScrapeMissed => "scrapeMissed",
        CoverMissing => "coverMissing",
    }
}

/// A game as the screens get it (shared library_game's library_game): the stored game as shown, without the game
/// page's long fields and the scrapers' bookkeeping.
///
/// PORT-NOTE: TS types the left-out metadata fields `never`, so tsc finds a reply that forgot libraryGame, while a
/// LibraryGame still goes wherever a Game is read. Rust has no such subtype: this is the same struct as Game (so it
/// too goes wherever a Game is read), and the left-out fields are simply `None` after `library_game`.
pub type LibraryGame = Game;

/// A game's long fields as shown (cloud and the user's own edit laid over): api.get_game_details.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_screenshots: Option<GameMetadataSteamScreenshots>,
}

/// The library as the screens get it (api.get_library): a LibrarySnapshot whose games are LibraryGames.
pub type ScreenLibrarySnapshot = LibrarySnapshot;
