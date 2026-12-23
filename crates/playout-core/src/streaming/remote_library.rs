// Pure library merge for Streaming. The host turns its library into an offer (`host_offer`): installed store games it
// can stream and ROM games it can stream or hand out, stripped of everything that only makes sense on the host (paths,
// launch and tracking specs, local media URLs). The client folds every paired host's offer into its own library
// (`build_remote_library`): a game this PC already has stays this PC's copy and only learns which hosts also have it;
// the rest become `remote:` games the UI shows next to the local ones.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use icu_collator::CollatorBorrowed;
use indexmap::{IndexMap, IndexSet};
use playout_shared::collation::base_collator;
use playout_shared::convert::without_xiso_suffix;
use playout_shared::i18n::system_locale;
use playout_shared::recomp_play::{
    plays_only_recomp, RECOMP_ACHIEVEMENTS_SOURCE as RECOMP_ACHIEVEMENTS_KEY,
};
use playout_shared::types::{
    DifficultyLevel, Game, GameMedia, GameMetadata, GameMetadataAchievements, GameMetadataHltb,
    GameMetadataLaunchboxGenres, GameMetadataLinks, GameMetadataLocalPlayers,
    GameMetadataReviewScore, GameMetadataReviewScoreSource, GameMetadataStatus,
    GameMetadataSteamScreenshots, GameMetadataSteamTags, GameUserData, LaunchSpec, MediaKind,
    RemoteGameInfo, RemoteLibrary, SourceId, SteamControls, SteamScreenshot, TrackingSpec,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::host_achievements::{sanitize_achievements_summary, AchievementsSummary};
use super::playtime_sync::{date_parse_ms, effective_skew, iso_of_ms, utf16_len, StoreCopy};
use crate::achievements::gog::js::{encode_uri_component, js_slice_start, to_iso_string};
use crate::convert::god::locale_compare;
use crate::emulation::rom_scanner::{rom_game_folder, stale_game_folder_size};
use crate::util::ids::hash_short;
use crate::util::text::{js_trim, sort_title};

/// `HostGame.user`: only the user's title, so the client shows the name the host's owner chose.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostGameUser {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_override: Option<String>,
}

/// One game a host offers over `GET /v1/library`: a `Game` without the fields that are paths and specs that only work
/// on the host (install_dir, exe_path, rom_path, launch, tracking, user, extra, media, remote, install_size,
/// rom_removed, launch_options, launch_name: the client must never see or rely on them), and what the host says of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostGame {
    pub id: String,
    pub source: SourceId,
    pub external_id: String,
    pub platform_id: String,
    pub title: String,
    pub sort_title: String,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_by_store: Option<bool>,
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<bool>,
    pub playtime_minutes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_playtime_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<String>,
    pub play_count: i64,
    pub added_at: String,
    pub metadata: GameMetadata,
    pub metadata_status: GameMetadataStatus,
    /// Kinds the host serves at `/v1/media/:gameId/:kind`: cover, hero, logo, icon, screenshot0..9.
    pub media_kinds: Vec<String>,
    /// Per kind, the revision of the host's image (`MEDIA_REV`: its file's write time): a client keeps the image it
    /// fetched until this changes, so art the host replaced (a game matched again) is fetched again. Absent from an
    /// older host, and for an image with none: such an image is kept as it was first fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_revs: Option<IndexMap<String, String>>,
    /// Only the user's title, so the client shows the name the host's owner chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<HostGameUser>,
    /// ROM games: the emulated system (ES-DE id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_id: Option<String>,
    /// A ROM card whose disc image went to the Recycle Bin for its recompilation (Game.rom_removed): still offered, so
    /// its favourite, play time and achievements keep syncing and a client's copy stays paired, but there is no file
    /// to download. Streaming it starts the recompilation on the host. Only ever `true` (absent otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_rom_file: Option<bool>,
    /// ROM games: every file of the ROM when known, else the size the host measured or was told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    /// The host's achievements of the game (its Steam / RetroAchievements account), unlocked of total. Not in
    /// `metadata`: a client copies the offer's metadata into its own copies of a game (import_from_host), and these
    /// counts are the host's. Shown on the client's host-only card only (host_achievements.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achievements: Option<AchievementsSummary>,
    /// ROM games: the RetroAchievements hash of the host's file (lower-case MD5), when the host worked it out (signed
    /// in to RetroAchievements or not). A client matches the ROM with its own RetroAchievements account by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ra_hash: Option<String>,
    /// The IGDB review score the host read for the game itself (its own record, without the metadata cloud's fields
    /// that `metadata.review_score` may show): what a client's copy of the game takes (review_scores_sync.rs). Absent
    /// when the host has no IGDB score of its own for it, and from an older host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igdb_score: Option<OfferedIgdbScore>,
}

impl StoreCopy for HostGame {
    fn source(&self) -> SourceId {
        self.source
    }
    fn store_playtime_minutes(&self) -> Option<i64> {
        self.store_playtime_minutes
    }
}

/// A host's own IGDB review score of a game, as its offer carries it (HostGame.igdb_score).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OfferedIgdbScore {
    #[serde(serialize_with = "playout_shared::types::js_num::serialize")]
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igdb_id: Option<i64>,
    /// When the host read it (ISO, the host's clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// A RetroAchievements ROM hash as an offer carries it (`/^[0-9a-f]{32}$/`).
fn is_ra_hash(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Screenshots the host serves: `screenshot0`..`screenshot9`.
pub const MAX_REMOTE_SCREENSHOTS: usize = 10;

const ART_KINDS: [MediaKind; 4] = [
    MediaKind::Cover,
    MediaKind::Hero,
    MediaKind::Logo,
    MediaKind::Icon,
];

/// A question [`HostOfferOptions`] asks of a game.
pub type HostOfferFn<'a, T> = Arc<dyn Fn(&Game) -> Option<T> + Send + Sync + 'a>;

#[derive(Clone, Default)]
pub struct HostOfferOptions<'a> {
    /// ROM set size (cue/bin tracks, m3u discs, folder contents) when the host has measured it.
    pub rom_set_size: Option<HostOfferFn<'a, i64>>,
    /// A ROM's RetroAchievements hash when the host worked it out (achievements_service.rs ra_hash_of).
    pub ra_hash: Option<HostOfferFn<'a, String>>,
    /// The host's own IGDB review score of a game (not the metadata cloud's), when it has one.
    pub igdb_score: Option<HostOfferFn<'a, OfferedIgdbScore>>,
}

/// The system of a ROM game: its launch spec, else the `rom:<system>:<hash>` id, else its platform.
pub fn rom_system_id(game: &Game) -> String {
    if let LaunchSpec::Emulator { system_id, .. } = &game.launch {
        if !system_id.is_empty() {
            return system_id.clone();
        }
    }
    // /^rom:([^:]+):/
    game.id
        .strip_prefix("rom:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(system, _)| system)
        .filter(|system| !system.is_empty())
        .unwrap_or(&game.platform_id)
        .to_string()
}

/// One of ART_KINDS' images of `media`.
fn art_of(media: &GameMedia, kind: MediaKind) -> Option<&str> {
    let url = match kind {
        MediaKind::Cover => &media.cover,
        MediaKind::Hero => &media.hero,
        MediaKind::Logo => &media.logo,
        MediaKind::Icon => &media.icon,
        MediaKind::Screenshot | MediaKind::Video => &None,
    };
    url.as_deref().filter(|url| !url.is_empty())
}

/// The image the user chose for `kind`.
fn custom_art_of(game: &Game, kind: MediaKind) -> Option<&str> {
    let custom = game.user.custom_media.as_ref()?;
    custom
        .get(&kind)
        .map(String::as_str)
        .filter(|url| !url.is_empty())
}

/// The screenshots the host serves of a game, each with its kind (`screenshot0`, ...).
fn offered_shots(game: &Game) -> impl Iterator<Item = (String, &str)> {
    game.media
        .screenshots
        .iter()
        .flatten()
        .take(MAX_REMOTE_SCREENSHOTS)
        .enumerate()
        .map(|(i, url)| (format!("screenshot{i}"), url.as_str()))
}

fn media_kinds_of(game: &Game) -> Vec<String> {
    let art = ART_KINDS
        .into_iter()
        .filter(|kind| art_of(&game.media, *kind).is_some() || custom_art_of(game, *kind).is_some())
        .map(|kind| kind.as_str().to_string());
    art.chain(offered_shots(game).map(|(kind, _)| kind))
        .collect()
}

/// A host image's revision as an offer carries it, a remote media URL (`?v=`) and a cache file's name.
pub static MEDIA_REV: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9]{1,24}$"));

/// Whether a cached host image is the revision asked for (its file is named `<stem>.v<rev>.<ext>`): false for the
/// file of an earlier revision that is served while the host's current one could not be fetched. True without a
/// usable revision (an older host: the file first fetched is the one there is).
pub fn is_media_revision(file: &str, rev: Option<&str>) -> bool {
    let Some(rev) = rev.filter(|r| !r.is_empty() && MEDIA_REV.is_match(r)) else {
        return true;
    };
    let name = file.rsplit(['\\', '/']).next().unwrap_or("");
    // JS `name.replace(/\.[^.]+$/, '')`: drop the last `.ext`, only when something follows the dot.
    let stem = match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => &name[..dot],
        _ => name,
    };
    stem.ends_with(&format!(".v{rev}"))
}

static URL_REV: LazyLock<Regex> = LazyLock::new(|| re("[?&]v=([^&#]+)"));

/// The revision of each image the host serves: the `?v=` of its media URL (image_cache.rs: the file's write time).
fn media_revs_of(game: &Game) -> IndexMap<String, String> {
    let art = ART_KINDS.into_iter().filter_map(|kind| {
        let url = custom_art_of(game, kind).or_else(|| art_of(&game.media, kind))?;
        Some((kind.as_str().to_string(), url))
    });
    art.chain(offered_shots(game))
        .filter_map(|(kind, url)| {
            let rev = URL_REV.captures(url)?.get(1)?.as_str();
            MEDIA_REV.is_match(rev).then(|| (kind, rev.to_string()))
        })
        .collect()
}

/// A number above 0, as whole bytes.
fn positive(value: Option<&Value>) -> Option<i64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n > 0.0).then(|| n.ceil() as i64)
}

fn known_size(game: &Game, options: &HostOfferOptions<'_>) -> Option<i64> {
    let above_zero = |bytes: &i64| *bytes > 0;
    let rom_set = options
        .rom_set_size
        .as_ref()
        .filter(|_| game.source == SourceId::Rom)
        .and_then(|size| size(game))
        .filter(above_zero);
    let folder_rom = is_game_folder_rom(game);
    // A dumped PS4 game's measurement counts only when it is of its whole folder (not one of its eboot.bin from before).
    let measured = game
        .install_size
        .as_ref()
        .filter(|size| {
            size.unmeasurable != Some(true) && !(folder_rom && stale_game_folder_size(game))
        })
        .map(|size| size.bytes)
        .filter(above_zero);
    rom_set
        .or_else(|| game.user.install_size.filter(above_zero))
        .or(measured)
        .or_else(|| {
            if folder_rom {
                return None;
            }
            positive(game.extra.as_ref()?.get("fileSize"))
        })
}

/// A dumped PS4 game: the scan's fileSize is its eboot.bin's, a sliver of the game; only the measured folder (its
/// install_size, when it is of that folder) is its size.
fn is_game_folder_rom(game: &Game) -> bool {
    let main_path = game.rom_path.as_deref().unwrap_or(&game.external_id);
    game.source == SourceId::Rom && rom_game_folder(main_path, game).is_some()
}

/// The metadata a client can use as its own: what describes the game (text, times, players, scores, tags, its Steam
/// screenshots' addresses). Left out: what is about this PC (achievements, its match bookkeeping) or changes by the
/// minute (current players), and this PC's files (saved screenshot thumbnails).
pub fn portable_metadata(metadata: Option<&GameMetadata>) -> GameMetadata {
    let Some(metadata) = metadata else {
        return GameMetadata::default();
    };
    let steam_screenshots = metadata
        .steam_screenshots
        .as_ref()
        .filter(|shots| !shots.items.is_empty())
        .map(|shots| GameMetadataSteamScreenshots {
            items: shots
                .items
                .iter()
                .map(|shot| SteamScreenshot {
                    thumbnail: shot.thumbnail.clone(),
                    full: shot.full.clone(),
                    ..Default::default()
                })
                .collect(),
            updated_at: shots.updated_at.clone(),
        });
    GameMetadata {
        achievements: None,
        current_players: None,
        name_match_rules: None,
        name_match_checked: None,
        rematch: None,
        rematch_tried: None,
        steam_screenshots,
        ..metadata.clone()
    }
}

/// The id a game goes by in this PC's offer: its own, but a stand-in for a game added by its .exe (no path).
pub fn offered_id(game: &Game) -> String {
    if game.source == SourceId::Manual {
        format!("manual:{}", hash_short(&game.id))
    } else {
        game.id.clone()
    }
}

/// What this PC offers its paired clients: every installed game, store games and games added by their .exe (they
/// stream) and ROM games (they stream, or the client downloads the files). Hidden games stay out: the owner hid them
/// here, so they are not offered either. A ROM card whose disc image went to the Recycle Bin for its recompilation
/// (Game.rom_removed) is offered with no_rom_file: it syncs as before, but there is no file to download.
pub fn host_offer<'a>(
    games: &[Game],
    options: impl Into<Option<HostOfferOptions<'a>>>,
) -> Vec<HostGame> {
    let options = options.into().unwrap_or_default();
    let mut offer: Vec<HostGame> = Vec::new();
    for game in games {
        // A recompilation's own card (shared/recomp_play recomp_only_key) has no file, but streams its recompilation.
        let recomp_only = plays_only_recomp(game);
        if (!game.installed && !recomp_only) || game.hidden {
            continue;
        }
        // (Every other source is a store, a game added by its .exe or a ROM: all of them are offered.)
        let is_rom = game.source == SourceId::Rom;
        let no_file = game.rom_removed.is_some() || recomp_only;
        let id = offered_id(game);
        // A game added by its .exe is known by the exe's path ("manual:c:/users/<name>/…"): clients get a stand-in.
        let external_id = match id.strip_prefix("manual:") {
            Some(stand_in) if game.source == SourceId::Manual => stand_in.to_string(),
            _ => game.external_id.clone(),
        };
        let title = game.user.title_override.as_deref().map(js_trim);
        let revs = media_revs_of(game);
        offer.push(HostGame {
            external_id,
            id,
            source: game.source,
            platform_id: game.platform_id.clone(),
            title: game.title.clone(),
            sort_title: game.sort_title.clone(),
            installed: game.installed,
            owned: game.owned,
            hidden: game.hidden,
            hidden_by_store: game.hidden_by_store,
            favorite: game.favorite,
            favorite_at: game.favorite_at.clone(),
            completed: game.completed,
            playtime_minutes: game.playtime_minutes,
            store_playtime_minutes: game.store_playtime_minutes,
            last_played: game.last_played.clone(),
            play_count: game.play_count,
            added_at: game.added_at.clone(),
            metadata: portable_metadata(Some(&game.metadata)),
            metadata_status: game.metadata_status,
            media_kinds: media_kinds_of(game),
            media_revs: (!revs.is_empty()).then_some(revs),
            user: title.filter(|t| !t.is_empty()).map(|title| HostGameUser {
                title_override: Some(title.to_string()),
            }),
            system_id: is_rom.then(|| rom_system_id(game)),
            no_rom_file: no_file.then_some(true),
            size_bytes: if no_file {
                None
            } else {
                known_size(game, &options)
            },
            achievements: game.metadata.achievements.as_ref().and_then(|counts| {
                sanitize_achievements_summary(serde_json::to_value(counts).ok().as_ref())
            }),
            ra_hash: options
                .ra_hash
                .as_ref()
                .filter(|_| is_rom && !no_file)
                .and_then(|hash| hash(game))
                .map(|hash| hash.to_lowercase())
                .filter(|hash| is_ra_hash(hash)),
            igdb_score: options
                .igdb_score
                .as_ref()
                .and_then(|score| score(game))
                .and_then(|score| {
                    sanitize_offered_igdb_score(serde_json::to_value(score).ok().as_ref())
                }),
        });
    }
    offer
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

/// A roman numeral II-XX as a number ("I" and "X" stay letters).
fn roman(word: &str) -> Option<&'static str> {
    Some(match word {
        "ii" => "2",
        "iii" => "3",
        "iv" => "4",
        "v" => "5",
        "vi" => "6",
        "vii" => "7",
        "viii" => "8",
        "ix" => "9",
        "xi" => "11",
        "xii" => "12",
        "xiii" => "13",
        "xiv" => "14",
        "xv" => "15",
        "xvi" => "16",
        "xvii" => "17",
        "xviii" => "18",
        "xix" => "19",
        "xx" => "20",
        _ => return None,
    })
}

/// JS `\s` (the `regex` crate's leaves the BOM out).
macro_rules! js_s {
    () => {
        r"[\s\x{FEFF}]"
    };
}

static MARKS: LazyLock<Regex> = LazyLock::new(|| re(r"\p{M}"));
static TRADEMARKS: LazyLock<Regex> = LazyLock::new(|| re("[™®©]"));
static BRACKETED: LazyLock<Regex> = LazyLock::new(|| re(concat!(js_s!(), r"*[(\[][^)\]]*[)\]]")));
/// JavaScript's `\b` knows ASCII letters only.
static TRAILING_ARTICLE: LazyLock<Regex> =
    LazyLock::new(|| re(concat!(",", js_s!(), r"*(?:the|a|an)(?-u:\b)")));
static NOT_LETTER_DIGIT: LazyLock<Regex> = LazyLock::new(|| re(r"[^\p{L}\p{N}]+"));

/// The matching key of a title, the same idea as the UI's copy_key but looser so the two PCs' stores agree: lower
/// case, accents and ™ ® © gone, bracketed tags gone ("(USA)", "[!]"), '&' read as "and", a leading or trailing
/// ", The" article dropped, roman numerals II-XX read as numbers ("Final Fantasy VII" = "Final Fantasy 7"), then only
/// letters and digits ("Spider-Man" = "Spiderman"). "I" and "X" stay letters: "Mega Man X" and "Mega Man 10" are two
/// different games. Empty when nothing is left.
pub fn title_key(title: &str) -> String {
    let text: String = title.nfkd().collect();
    let text = MARKS.replace_all(&text, "");
    let text = TRADEMARKS.replace_all(&text, "");
    let text = BRACKETED.replace_all(&text, " ");
    let text = text.to_lowercase().replace('&', " and ");
    let text = TRAILING_ARTICLE.replace_all(&text, " ");
    let text = NOT_LETTER_DIGIT.replace_all(&text, " ");
    let mut words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    if words.len() > 1 && matches!(words[0], "the" | "a" | "an") {
        words.remove(0);
    }
    words.into_iter().map(|w| roman(w).unwrap_or(w)).collect()
}

fn release_year(metadata: &GameMetadata) -> Option<i64> {
    // /^(\d{4})/
    let year = metadata.release_date.as_deref()?.get(..4)?;
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    year.parse().ok()
}

/// Two release years are one game's: within a year of each other, or one of them not known.
fn years_agree(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= 1,
        _ => true,
    }
}

/// What the matching reads of a game: this PC's `Game` and a host's `HostGame`.
trait Matchable {
    fn id(&self) -> &str;
    fn source(&self) -> SourceId;
    fn platform_id(&self) -> &str;
    fn external_id(&self) -> &str;
    fn title(&self) -> &str;
    fn title_override(&self) -> Option<&str>;
    fn metadata(&self) -> &GameMetadata;
}

impl Matchable for Game {
    fn id(&self) -> &str {
        &self.id
    }
    fn source(&self) -> SourceId {
        self.source
    }
    fn platform_id(&self) -> &str {
        &self.platform_id
    }
    fn external_id(&self) -> &str {
        &self.external_id
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn title_override(&self) -> Option<&str> {
        self.user.title_override.as_deref()
    }
    fn metadata(&self) -> &GameMetadata {
        &self.metadata
    }
}

impl Matchable for HostGame {
    fn id(&self) -> &str {
        &self.id
    }
    fn source(&self) -> SourceId {
        self.source
    }
    fn platform_id(&self) -> &str {
        &self.platform_id
    }
    fn external_id(&self) -> &str {
        &self.external_id
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn title_override(&self) -> Option<&str> {
        self.user.as_ref()?.title_override.as_deref()
    }
    fn metadata(&self) -> &GameMetadata {
        &self.metadata
    }
}

/// Every title key a game answers to: its scanned title and the user's title.
fn keys_of<G: Matchable>(game: &G) -> IndexSet<String> {
    [Some(game.title()), game.title_override()]
        .into_iter()
        .flatten()
        .map(title_key)
        .filter(|key| !key.is_empty())
        .collect()
}

/// `is_recomp_card` of the two fields it reads.
fn is_recomp_card_of(source: SourceId, external_id: &str) -> bool {
    source == SourceId::Rom && external_id.starts_with("Recompilations/")
}

/// A host's card for a recompilation whose game is not in its library (LibraryService.add_recomp_game names it
/// "Recompilations/<title key>"): no ROM file, so it is the same game as a ROM of its system by title.
pub fn is_recomp_card(game: &Game) -> bool {
    is_recomp_card_of(game.source, &game.external_id)
}

/// One game whatever its discs or tracks are called: "Game (Disc 1).cue" is the "Game.m3u" playlist's game.
static DISC_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"[\s\x{FEFF}._-]*[(\[]?(?-u:\b)(?:disc|disk|cd|track)",
        js_s!(),
        r"*[0-9]+[)\]]?"
    ))
});
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(concat!(js_s!(), "+")));

/// `name.replace(/\.[^.]*$/, '')`.
fn without_extension(name: &str) -> &str {
    name.rfind('.').map_or(name, |dot| &name[..dot])
}

/// A ROM's file name without its folder or extension, lower case ("snes/Game (USA).sfc" -> "game (usa)").
pub fn rom_stem(external_id: &str) -> String {
    let mut parts: Vec<&str> = external_id
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let file = parts.pop().unwrap_or("");
    // A trimmed Xbox image ("Halo.xiso.iso", what Trim Games and Convert make of "Halo.iso") is the same game.
    let mut name = without_xiso_suffix(without_extension(file));
    // A game folder's fixed executable or launcher (a PS4 dump's eboot.bin, an Xbox game's default.xbe, a DOS game's
    // GAME.BAT) is named by its folder. Never a disc or cartridge image: "PS2/Favorites 1/Game.iso" is the game "game",
    // not the sub-folder it is sorted into.
    let ext = file.get(name.len()..).unwrap_or("").to_lowercase();
    if GENERIC_ROM_FILES.contains(&name.to_lowercase().as_str())
        && (LAUNCHER_EXTENSIONS.contains(&ext.as_str())
            || GAME_FOLDER_EXECUTABLES.contains(&file.to_lowercase().as_str()))
        && parts.len() > 1
    {
        if let Some(folder) = parts.pop() {
            name = without_extension(folder).to_string();
        }
    }
    let lower = name.to_lowercase();
    let one_game = DISC_NUMBER.replace_all(&lower, "");
    js_trim(&SPACES.replace_all(&one_game, " ")).to_string()
}

/// File names a game folder's executable or launcher always has: the folder names the game.
const GENERIC_ROM_FILES: &[&str] = &["eboot", "default", "boot", "main", "game", "index", "start"];

/// Extensions of executables, launchers and scripts (never a disc or cartridge image).
const LAUNCHER_EXTENSIONS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".com", ".lnk", ".url", ".conf", ".sh", ".html", ".htm", ".xbe",
    ".xex", ".dol", ".elf", ".self", ".rpx",
];

/// Exact launch files whose extension is also used by images (.bin): a PS4 dump's eboot.bin.
const GAME_FOLDER_EXECUTABLES: &[&str] = &["eboot.bin", "boot.bin"];

/// Index of games by the keys a host game can match on. Games are known by their place in the order they were added.
#[derive(Default)]
struct MatchIndex {
    games: Vec<IndexedGame>,
    by_id: HashMap<String, Vec<usize>>,
    pc_by_title: HashMap<String, Vec<usize>>,
    rom_by_external: HashMap<String, Vec<usize>>,
    rom_by_stem: HashMap<String, Vec<usize>>,
    rom_by_title: HashMap<String, Vec<usize>>,
    recomp_card_by_title: HashMap<String, Vec<usize>>,
}

/// What `find` reads of an indexed game.
struct IndexedGame {
    source: SourceId,
    year: Option<i64>,
}

fn external_key<G: Matchable>(game: &G) -> String {
    format!(
        "{}|{}",
        game.platform_id(),
        game.external_id().to_lowercase()
    )
}

/// `<platform>|<key>`: a ROM's file name or title on its system.
fn system_key<G: Matchable>(game: &G, key: &str) -> String {
    format!("{}|{key}", game.platform_id())
}

impl MatchIndex {
    fn of(games: &[Game]) -> Self {
        let mut index = MatchIndex::default();
        for game in games {
            index.add(game);
        }
        index
    }

    fn add<G: Matchable>(&mut self, game: &G) {
        let at = self.games.len();
        let push = |map: &mut HashMap<String, Vec<usize>>, key: String| {
            map.entry(key).or_default().push(at);
        };
        push(&mut self.by_id, game.id().to_string());
        if game.source() == SourceId::Rom {
            push(&mut self.rom_by_external, external_key(game));
            let stem = rom_stem(game.external_id());
            if !stem.is_empty() {
                push(&mut self.rom_by_stem, system_key(game, &stem));
            }
            let recomp_card = is_recomp_card_of(game.source(), game.external_id());
            // Indexed by title only to meet a recompilation card (the other way round, in find).
            for key in keys_of(game) {
                let key = system_key(game, &key);
                if recomp_card {
                    push(&mut self.recomp_card_by_title, key.clone());
                }
                push(&mut self.rom_by_title, key);
            }
        } else {
            for key in keys_of(game) {
                push(&mut self.pc_by_title, key);
            }
        }
        self.games.push(IndexedGame {
            source: game.source(),
            year: release_year(game.metadata()),
        });
    }

    /// Every indexed game that is the same game as `game`: by id first, then by file, then by title.
    fn find<G: Matchable>(&self, game: &G) -> IndexSet<usize> {
        fn at<'m>(
            map: &'m HashMap<String, Vec<usize>>,
            key: &str,
        ) -> impl Iterator<Item = usize> + 'm {
            map.get(key).into_iter().flatten().copied()
        }
        let year = release_year(game.metadata());
        let mut found: IndexSet<usize> = at(&self.by_id, game.id()).collect();
        if game.source() == SourceId::Rom {
            found.extend(at(&self.rom_by_external, &external_key(game)));
            // The same ROM file name (any format: "Game (USA).chd" is "Game (USA).cue"), never just the title: the
            // "(Europe)" and "(USA)" releases, revisions and hacks are different ROMs, each shown.
            let stem = rom_stem(game.external_id());
            if !stem.is_empty() {
                found.extend(at(&self.rom_by_stem, &system_key(game, &stem)));
            }
            // A recompilation's card has no ROM file: it is the same game as a ROM of its system by title (and year),
            // the host's card and this PC's ROM or this PC's card and the host's ROM.
            let by_title = if is_recomp_card_of(game.source(), game.external_id()) {
                &self.rom_by_title
            } else {
                &self.recomp_card_by_title
            };
            for key in keys_of(game) {
                found.extend(
                    at(by_title, &system_key(game, &key))
                        .filter(|i| years_agree(self.games[*i].year, year)),
                );
            }
        } else {
            for key in keys_of(game) {
                found.extend(at(&self.pc_by_title, &key).filter(|i| {
                    let g = &self.games[*i];
                    // Two products from one store are two games even under one title (Steam has Doom 1993 and Doom
                    // 2016): a missing year must not fold them together. Same-store copies only match by id, above.
                    g.source != SourceId::Rom
                        && g.source != game.source()
                        && years_agree(g.year, year)
                }));
            }
        }
        found
    }
}

/// The URL the UI loads a host's image from; the media protocol fetches it through the host connection.
pub fn remote_media_url(
    host_id: &str,
    host_game_id: &str,
    kind: &str,
    rev: Option<&str>,
) -> String {
    let url = format!(
        "media://remote/{}/{}/{kind}",
        encode_uri_component(host_id),
        encode_uri_component(host_game_id)
    );
    // The host's revision of the image: a replaced image has another URL, so no cache keeps showing the old one.
    match rev.filter(|rev| !rev.is_empty()) {
        Some(rev) => format!("{url}?v={rev}"),
        None => url,
    }
}

/// The id a host-only game has on this PC.
pub fn remote_game_id(host_id: &str, host_game_id: &str) -> String {
    format!("remote:{host_id}:{host_game_id}")
}

/// What a host id may look like. Host game ids contain colons, so `remote:<hostId>:<hostGameId>` only parses back when
/// host ids never do; `build_remote_library` skips a host whose id breaks this rather than let it pose as another host.
pub static HOST_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9._-]{1,128}$"));

/// Longest host game id accepted; real ones are a source plus a store id or a hash.
const MAX_HOST_GAME_ID: usize = 512;

/// The two parts of a `remote:` id ([`parse_remote_game_id`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGameId {
    pub host_id: String,
    pub host_game_id: String,
}

/// Parses `remote:<hostId>:<hostGameId>` (host game ids contain colons; host ids never do).
pub fn parse_remote_game_id(id: &str) -> Option<RemoteGameId> {
    let (host_id, host_game_id) = id.strip_prefix("remote:")?.split_once(':')?;
    (!host_id.is_empty() && !host_game_id.is_empty()).then(|| RemoteGameId {
        host_id: host_id.to_string(),
        host_game_id: host_game_id.to_string(),
    })
}

/// `/^(cover|hero|logo|icon|screenshot\d)$/`.
fn is_media_kind(kind: &str) -> bool {
    match kind.strip_prefix("screenshot") {
        Some(number) => number.len() == 1 && number.as_bytes()[0].is_ascii_digit(),
        None => ART_KINDS.iter().any(|art| art.as_str() == kind),
    }
}

/// A non-empty text.
fn text(value: Option<&Value>) -> Option<&str> {
    value?.as_str().filter(|s| !s.is_empty())
}

/// A non-empty text, its first `max` characters.
fn text_up_to(value: Option<&Value>, max: usize) -> Option<String> {
    text(value).map(|s| js_slice_start(s, max).to_string())
}

/// The non-empty texts of a list; None when there is none. At most `items` of them, each its first `max` characters.
fn strings(value: Option<&Value>, items: usize, max: usize) -> Option<Vec<String>> {
    let list: Vec<String> = value?
        .as_array()?
        .iter()
        .filter_map(|item| text_up_to(Some(item), max))
        .take(items)
        .collect();
    (!list.is_empty()).then_some(list)
}

/// A number from 0 up.
fn num(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

/// `num` for a field that is a whole number (a count, an id).
// PORT-NOTE: the TypeScript kept a fraction a broken host sent here; it is cut off.
fn whole(value: Option<&Value>) -> Option<i64> {
    num(value).map(|n| n as i64)
}

/// A date text `Date.parse` reads, of at most 40 characters.
fn date_text(value: Option<&Value>) -> Option<String> {
    text(value)
        .filter(|s| utf16_len(s) <= 40 && date_parse_ms(s).is_some())
        .map(str::to_string)
}

/// A host game's controller / VR support (GameMetadata.steam_tags.controls), only the values PlayOut knows.
fn controls_from(raw: Option<&Value>) -> Option<SteamControls> {
    let c = raw?.as_object()?;
    fn known<T: std::str::FromStr>(value: Option<&Value>) -> Option<T> {
        value?.as_str()?.parse().ok()
    }
    Some(SteamControls {
        controller: known(c.get("controller")),
        vr: known(c.get("vr")),
        touch: known(c.get("touch")),
        keyboard: known(c.get("keyboard")),
        lightgun: known(c.get("lightgun")),
    })
}

/// Steam's own image servers only: these addresses are downloaded from on this PC.
fn is_steam_image(value: &str) -> bool {
    if utf16_len(value) > 500 {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").to_lowercase();
    url.scheme() == "https"
        && [
            "steamstatic.com",
            "akamaihd.net",
            "steampowered.com",
            "steamusercontent.com",
        ]
        .iter()
        .any(|h| {
            host.strip_suffix(h)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        })
}

static WEB_URL: LazyLock<Regex> = LazyLock::new(|| re("^(?i:https?)://"));
static SOURCE_KEY: LazyLock<Regex> = LazyLock::new(|| re("^[A-Za-z0-9:_-]{1,48}$"));

/// The metadata fields the UI reads, each with the type it expects; anything else is dropped.
fn sanitize_metadata(raw: Option<&Value>) -> GameMetadata {
    let mut out = GameMetadata::default();
    let Some(m) = raw.and_then(Value::as_object) else {
        return out;
    };
    let object = |key: &str| -> Option<&Map<String, Value>> { m.get(key)?.as_object() };
    // Capped: a host's text ends up in this PC's own library (copied into its games), so none may be outsized.
    out.description = text_up_to(m.get("description"), 64_000);
    out.short_description = text_up_to(m.get("shortDescription"), 2_000);
    out.release_date = text_up_to(m.get("releaseDate"), 64);
    out.updated_at = text_up_to(m.get("updatedAt"), 64);
    out.developers = strings(m.get("developers"), 50, 200);
    out.publishers = strings(m.get("publishers"), 50, 200);
    out.genres = strings(m.get("genres"), 50, 200);
    out.tags = strings(m.get("tags"), 50, 200);
    out.rating = num(m.get("rating")).filter(|rating| *rating <= 100.0);
    out.players = text(m.get("players"))
        .filter(|players| utf16_len(players) <= 32)
        .map(str::to_string);
    if let Some(hltb) = object("hltb") {
        let kept = GameMetadataHltb {
            main: num(hltb.get("main")),
            extra: num(hltb.get("extra")),
            completionist: num(hltb.get("completionist")),
            solo: num(hltb.get("solo")),
            rules: whole(hltb.get("rules")),
            combined: hltb.get("combined").and_then(Value::as_bool),
            updated_at: text(hltb.get("updatedAt")).map(str::to_string),
            missed_at: None,
        };
        out.hltb = (kept != GameMetadataHltb::default()).then_some(kept);
    }
    if let Some(players) = object("localPlayers") {
        let kept = GameMetadataLocalPlayers {
            max: whole(players.get("max")),
            coop: players.get("coop").and_then(Value::as_bool),
            launchbox_id: whole(players.get("launchboxId")),
            updated_at: text(players.get("updatedAt")).map(str::to_string),
            missed_at: None,
        };
        out.local_players = (kept != GameMetadataLocalPlayers::default()).then_some(kept);
    }
    // LaunchBox's genres, shown instead of `genres` for a game that is not a Steam game (shared genres.rs).
    if let Some(genres) = object("launchboxGenres") {
        let kept = GameMetadataLaunchboxGenres {
            genres: strings(genres.get("genres"), 10, 60),
            launchbox_id: whole(genres.get("launchboxId")),
            updated_at: text_up_to(genres.get("updatedAt"), 64),
            missed_at: text_up_to(genres.get("missedAt"), 64),
        };
        out.launchbox_genres = (kept != GameMetadataLaunchboxGenres::default()).then_some(kept);
    }
    if let Some(review) = object("reviewScore") {
        if let Some(score) = num(review.get("score")) {
            let source: Option<GameMetadataReviewScoreSource> = review
                .get("source")
                .and_then(Value::as_str)
                .and_then(|source| source.parse().ok());
            out.review_score = Some(GameMetadataReviewScore {
                score: Some(score),
                source,
                count: whole(review.get("count")),
                // The IGDB game it is from: a client's copy that takes the score (review_scores_sync.rs) keeps it.
                igdb_id: num(review.get("igdbId"))
                    .filter(|id| {
                        source == Some(GameMetadataReviewScoreSource::Igdb)
                            && id.fract() == 0.0
                            && *id > 0.0
                    })
                    .map(|id| id as i64),
                label: text(review.get("label"))
                    .filter(|label| utf16_len(label) <= 64)
                    .map(str::to_string),
                updated_at: text(review.get("updatedAt")).map(str::to_string),
                ..Default::default()
            });
        }
    }
    // Filters > Difficulty: the host's (or its cloud's) pick, a known level only; none = Medium here too.
    out.difficulty = m
        .get("difficulty")
        .and_then(Value::as_str)
        .and_then(|level| level.parse::<DifficultyLevel>().ok());
    if let Some(steam_tags) = object("steamTags") {
        let tags = strings(steam_tags.get("tags"), 50, usize::MAX);
        // The game page's Workshop link: shown only when the host knows the app has one.
        let workshop = steam_tags.get("workshop").and_then(Value::as_bool);
        // A record with no tags still counts for its Workshop answer (a game whose page asked Steam: check_workshop).
        if tags.is_some() || workshop.is_some() {
            out.steam_tags = Some(GameMetadataSteamTags {
                tags: tags.unwrap_or_default(),
                updated_at: text(steam_tags.get("updatedAt")).map(str::to_string),
                controls: controls_from(steam_tags.get("controls")),
                workshop,
                ..Default::default()
            });
        }
    }
    if let Some(shots) = object("steamScreenshots") {
        let image = |item: &Value, key: &str| -> Option<String> {
            text(item.get(key))
                .filter(|address| is_steam_image(address))
                .map(str::to_string)
        };
        let items: Vec<SteamScreenshot> = shots
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(SteamScreenshot {
                    thumbnail: image(item, "thumbnail")?,
                    full: image(item, "full")?,
                    ..Default::default()
                })
            })
            .take(50)
            .collect();
        if !items.is_empty() {
            out.steam_screenshots = Some(GameMetadataSteamScreenshots {
                items,
                updated_at: text(shots.get("updatedAt")).unwrap_or("").to_string(),
            });
        }
    }
    if let Some(links) = object("links") {
        let web = |key: &str| {
            text(links.get(key))
                .filter(|link| WEB_URL.is_match(link))
                .map(str::to_string)
        };
        let kept = GameMetadataLinks {
            store: web("store"),
            website: web("website"),
        };
        out.links = (kept != GameMetadataLinks::default()).then_some(kept);
    }
    if let Some(sources) = object("sources") {
        // Match ids and art bookkeeping keys only ("igdb", "art:cover"), short, and a few dozen at most.
        let sources: IndexMap<String, String> = sources
            .iter()
            .filter(|(key, _)| SOURCE_KEY.is_match(key))
            .filter_map(|(key, value)| Some((key.clone(), text(Some(value))?.to_string())))
            .filter(|(_, value)| utf16_len(value) <= 500)
            .take(64)
            .collect();
        out.sources = (!sources.is_empty()).then_some(sources);
    }
    out
}

/// An offered IGDB score checked field by field; None when unusable.
pub fn sanitize_offered_igdb_score<'a>(
    raw: impl Into<Option<&'a Value>>,
) -> Option<OfferedIgdbScore> {
    let r = raw.into()?.as_object()?;
    // A whole number from `min` to `max` (`3.0` is one, as in JavaScript).
    let integer = |key: &str, min: f64, max: f64| -> Option<f64> {
        let n = r.get(key)?.as_f64()?;
        (n.fract() == 0.0 && n >= min && n <= max).then_some(n)
    };
    Some(OfferedIgdbScore {
        score: integer("score", 0.0, 100.0)?,
        count: integer("count", 0.0, 1e9).map(|n| n as i64),
        igdb_id: integer("igdbId", 1.0, 1e10).map(|n| n as i64),
        updated_at: date_text(r.get("updatedAt")),
    })
}

/// A host game as received, checked field by field: the offer comes over the network, so a broken or hostile host
/// must not be able to hand the UI a game with a missing title or an unknown source. None when unusable.
pub fn sanitize_host_game<'a>(raw: impl Into<Option<&'a Value>>) -> Option<HostGame> {
    let g = raw.into()?.as_object()?;
    let id = text(g.get("id"))?;
    let host_title = text(g.get("title"))?;
    let platform_id = text(g.get("platformId"))?;
    let external_id = g.get("externalId")?.as_str()?;
    // The id goes into remote ids, media urls and requests back to the host.
    if utf16_len(id) > MAX_HOST_GAME_ID || id.chars().any(|c| c < ' ' || c == '\u{7f}') {
        return None;
    }
    let source: SourceId = g.get("source")?.as_str()?.parse().ok()?;
    // An older host titled a trimmed Xbox image by its file name less only ".iso" ("Halo.xiso"): the game's name is
    // "Halo" here (recompilation matching, copies, search), whatever version the host runs.
    let title = if source == SourceId::Rom {
        without_xiso_suffix(host_title)
    } else {
        host_title.to_string()
    };
    let sort_title = if title != host_title {
        sort_title(&title)
    } else {
        match text(g.get("sortTitle")) {
            Some(sort_title) => sort_title.to_string(),
            None => host_title.to_lowercase(),
        }
    };
    let media_kinds: IndexSet<&str> = g
        .get("mediaKinds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|kind| is_media_kind(kind))
        .collect();
    let media_revs: IndexMap<String, String> = match g.get("mediaRevs").and_then(Value::as_object) {
        Some(revs) => media_kinds
            .iter()
            .filter_map(|kind| {
                let rev = text(revs.get(*kind)).filter(|rev| MEDIA_REV.is_match(rev))?;
                Some((kind.to_string(), rev.to_string()))
            })
            .collect(),
        None => IndexMap::new(),
    };
    let title_override = g
        .get("user")
        .and_then(|user| text(user.get("titleOverride")));
    Some(HostGame {
        id: id.to_string(),
        source,
        external_id: external_id.to_string(),
        platform_id: platform_id.to_string(),
        title,
        sort_title,
        installed: true,
        owned: None,
        hidden: false,
        hidden_by_store: None,
        // The host's favourite (the favourites sync shows it on a host-only game's card; rebuild() drops it while the
        // sync is off here).
        favorite: g.get("favorite") == Some(&Value::Bool(true)),
        favorite_at: date_text(g.get("favoriteAt")),
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        // When the host's copy was last played, on the host's clock (last_played_here puts it on this PC's). Its play
        // time and play count stay the host's own.
        last_played: date_text(g.get("lastPlayed")),
        play_count: 0,
        added_at: text(g.get("addedAt")).unwrap_or("").to_string(),
        metadata: sanitize_metadata(g.get("metadata")),
        metadata_status: match g.get("metadataStatus").and_then(Value::as_str) {
            Some("done") => GameMetadataStatus::Done,
            _ => GameMetadataStatus::None,
        },
        media_kinds: media_kinds.iter().map(|kind| kind.to_string()).collect(),
        media_revs: (!media_revs.is_empty()).then_some(media_revs),
        user: title_override.map(|title| HostGameUser {
            title_override: Some(title.to_string()),
        }),
        system_id: text(g.get("systemId")).map(str::to_string),
        no_rom_file: (g.get("noRomFile") == Some(&Value::Bool(true))).then_some(true),
        size_bytes: positive(g.get("sizeBytes")),
        achievements: sanitize_achievements_summary(g.get("achievements")),
        ra_hash: g
            .get("raHash")
            .and_then(Value::as_str)
            .filter(|hash| source == SourceId::Rom && is_ra_hash(hash))
            .map(str::to_string),
        igdb_score: sanitize_offered_igdb_score(g.get("igdbScore")),
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostOfferInput {
    pub host_id: String,
    pub host_name: String,
    /// Not reachable now: these are the games it offered when last reached.
    pub offline: Option<bool>,
    /// The host's offer as received; entries are checked with `sanitize_host_game`.
    pub games: Vec<Value>,
    /// The host's clock minus this PC's, in ms (its games' last played are dated on the host's clock). None: the host
    /// sent no clock with its offer, an older PlayOut. Its games then show no last played: that host cannot leave the
    /// dates out while its own play time sync is off, so they are not this PC's to show.
    pub skew_ms: Option<f64>,
}

/// A last played dated further ahead than this (on this PC's clock) is dropped: a wrong clock, not a play.
const MAX_LAST_PLAYED_AHEAD_MS: i64 = 24 * 60 * 60 * 1000;

/// When a host's game was last played, on this PC's clock: `iso` is the host's own time (`skew_ms` = the host's clock
/// minus this PC's, 0 by default; a difference that is the request's own timing is ignored, as the play time sync
/// does). None for none, one that is no date, or one more than a day ahead of `now_ms`. One less far ahead (the clocks
/// disagree, or the date was never on the host's clock: a store's own last played) is taken as now: a host's date never
/// outranks a play made on this PC in Recent or Sort > Recently played.
pub fn last_played_here(
    iso: Option<&str>,
    now_ms: i64,
    skew_ms: impl Into<Option<f64>>,
) -> Option<String> {
    let iso = iso.filter(|iso| !iso.is_empty())?;
    let at = date_parse_ms(iso)? as f64 - effective_skew(skew_ms.into());
    if at < 0.0 || at > (now_ms + MAX_LAST_PLAYED_AHEAD_MS) as f64 {
        return None;
    }
    iso_of_ms(at.min(now_ms as f64))
}

/// When `host` last played its `game`, on this PC's clock; none from a host that sent no clock
/// (HostOfferInput.skew_ms).
fn played_on_host(host: &HostOfferInput, game: &HostGame, now_ms: i64) -> Option<String> {
    let skew_ms = host.skew_ms?;
    last_played_here(game.last_played.as_deref(), now_ms, skew_ms)
}

/// `card` with a later last played, when `played` is one (a game several hosts have: the latest of them).
fn raise_last_played(card: &mut Game, played: Option<String>) {
    let Some(played) = played else {
        return;
    };
    if card.last_played.as_ref().is_none_or(|kept| played > *kept) {
        card.last_played = Some(played);
    }
}

fn info_for(host: &HostOfferInput, game: &HostGame) -> RemoteGameInfo {
    RemoteGameInfo {
        host_id: host.host_id.clone(),
        host_name: host.host_name.clone(),
        host_game_id: game.id.clone(),
        streamable: true,
        downloadable: game.source == SourceId::Rom && game.no_rom_file != Some(true),
        offline: host.offline.filter(|offline| *offline),
        size_bytes: game.size_bytes,
        ra_hash: game.ra_hash.clone(),
    }
}

fn media_for(host_id: &str, game: &HostGame) -> GameMedia {
    let url = |kind: &str| -> Option<String> {
        let rev = game.media_revs.as_ref().and_then(|revs| revs.get(kind));
        game.media_kinds
            .iter()
            .any(|k| k == kind)
            .then(|| remote_media_url(host_id, &game.id, kind, rev.map(String::as_str)))
    };
    let shots: Vec<String> = (0..MAX_REMOTE_SCREENSHOTS)
        .filter_map(|i| url(&format!("screenshot{i}")))
        .collect();
    GameMedia {
        cover: url("cover"),
        hero: url("hero"),
        logo: url("logo"),
        icon: url("icon"),
        screenshots: (!shots.is_empty()).then_some(shots),
        ..Default::default()
    }
}

/// A host's game as this PC would show it, with its download / stream facts (streaming_service: a recompilation card's
/// original on a host is matched and downloaded through it even when it is folded into a local card).
pub fn host_game_as_game(host: &HostOfferInput, game: &HostGame, now: &str) -> Game {
    to_remote_game(host, game, info_for(host, game), now)
}

/// A host-only game as this PC shows it. Per-PC facts (playtime, hidden) start empty: they belong to whoever plays
/// here. Its favourite is the host's (the favourites sync makes it a favourite there), and so are its achievements
/// (host_achievements.rs) and when it was last played (the host's last played counts its own play, a stream to any
/// client and the sessions its other clients sent it; Home's Recent row and Sort > Recently played go by it, and
/// rebuild() drops it while the play time sync is off here). Launch and tracking are inert placeholders; Stream and
/// Download go through the streaming service.
fn to_remote_game(host: &HostOfferInput, game: &HostGame, info: RemoteGameInfo, now: &str) -> Game {
    let mut metadata = game.metadata.clone();
    // The host's achievement counts show as a game's own do (the full list comes from the host when opened).
    if let Some(counts) = &game.achievements {
        metadata.achievements = Some(GameMetadataAchievements {
            unlocked: counts.unlocked,
            total: counts.total,
            updated_at: now.to_string(),
        });
    }
    let title_override = game
        .user
        .as_ref()
        .and_then(|user| user.title_override.clone())
        .filter(|title| !title.is_empty());
    let mut remote = Game {
        id: remote_game_id(&host.host_id, &game.id),
        source: game.source,
        external_id: game.external_id.clone(),
        platform_id: game.platform_id.clone(),
        title: game.title.clone(),
        sort_title: game.sort_title.clone(),
        installed: false,
        owned: Some(false),
        install_dir: None,
        exe_path: None,
        rom_path: None,
        rom_removed: None,
        launch: LaunchSpec::Uri { uri: String::new() },
        tracking: TrackingSpec::None,
        launch_options: None,
        launch_name: None,
        hidden: false,
        hidden_by_store: None,
        favorite: game.favorite,
        favorite_at: None,
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        last_played: None,
        play_count: 0,
        added_at: if game.added_at.is_empty() {
            now.to_string()
        } else {
            game.added_at.clone()
        },
        metadata,
        media: media_for(&host.host_id, game),
        metadata_status: game.metadata_status,
        user: GameUserData {
            title_override,
            ..Default::default()
        },
        extra: None,
        remote: Some(info),
        install_size: None,
        unknown: Default::default(),
    };
    if let Some(now_ms) = date_parse_ms(now) {
        raise_last_played(&mut remote, played_on_host(host, game, now_ms));
    }
    remote
}

/// Only a copy that is surely the same game fills this PC's data from a host's (its metadata and art): the same id
/// (the same store game), a ROM of the same file, or a game whose release years are both known and agree. A title
/// alone ("Doom": 1993 or 2016?) is not enough.
pub fn surely_same_game(mine: &Game, theirs: &HostGame) -> bool {
    if mine.id == theirs.id || mine.source == SourceId::Rom {
        return true;
    }
    match (release_year(&mine.metadata), release_year(&theirs.metadata)) {
        (Some(a), Some(b)) => (a - b).abs() <= 1,
        _ => false,
    }
}

/// This PC's games that are the same game as each of a host's, by the host's game id: exactly the matches
/// build_remote_library folds (a host game shown as this PC's card, the host in its also_on_host), so the favourites
/// and play time sync every game the Library shows as one, and no other. Host games none of this PC's match are left
/// out (they are `remote:` cards, whose favourite is the host's).
pub fn local_matches(
    client_games: &[Game],
    host_games: &[HostGame],
) -> IndexMap<String, Vec<Game>> {
    let index = MatchIndex::of(client_games);
    let mut out: IndexMap<String, Vec<Game>> = IndexMap::new();
    for game in host_games {
        let found = index.find(game);
        if !found.is_empty() {
            let copies = found.into_iter().map(|i| client_games[i].clone()).collect();
            out.insert(game.id.clone(), copies);
        }
    }
    out
}

/// The collator of `a.localeCompare(b, undefined, { sensitivity: 'base' })`: case and accents never tell two names
/// apart.
static HOST_NAME_COLLATOR: LazyLock<CollatorBorrowed<'static>> =
    LazyLock::new(|| base_collator(Some(system_locale())));

/// `also_on_host[game_id]` with one more host (one that is listed already stays as it is).
fn add_info(
    also_on_host: &mut IndexMap<String, Vec<RemoteGameInfo>>,
    game_id: &str,
    info: &RemoteGameInfo,
) {
    let list = also_on_host.entry(game_id.to_string()).or_default();
    if !list.iter().any(|i| i.host_id == info.host_id) {
        list.push(info.clone());
    }
}

/// Folds the paired hosts' offers into what this PC shows. A host game this PC also has (same id; PC games: same title
/// key and release years within 1; ROMs: same system and same relative path or file name) adds that host to
/// `also_on_host[localId]` for every matching local copy, and no card of its own. The rest become `remote:` games; a
/// game several hosts have becomes one card, from the first host by name, and then `also_on_host[remoteId]` lists every
/// host that has it (the card's own host first) so the Stream menu can offer each. One host is listed once per game
/// even when it has two copies (Steam and GOG): either streams the same game.
pub fn build_remote_library(
    client_games: &[Game],
    hosts: &[HostOfferInput],
    now: impl Into<Option<DateTime<Utc>>>,
) -> RemoteLibrary {
    let now = now.into().unwrap_or_else(Utc::now);
    let now_ms = now.timestamp_millis();
    let stamp = to_iso_string(&now);
    let local = MatchIndex::of(client_games);

    let mut also_on_host: IndexMap<String, Vec<RemoteGameInfo>> = IndexMap::new();
    let mut games: Vec<Game> = Vec::new();
    // Every card is indexed as it is made, so a place in the index is a place in `games`.
    let mut remote_index = MatchIndex::default();
    let mut ordered: Vec<&HostOfferInput> = hosts.iter().collect();
    ordered.sort_by(|a, b| {
        HOST_NAME_COLLATOR
            .compare(&a.host_name, &b.host_name)
            .then_with(|| locale_compare(&a.host_id, &b.host_id))
    });
    let mut seen_hosts: HashSet<&str> = HashSet::new();
    for host in ordered {
        // A host listed twice (a stale entry, a renamed host) would otherwise duplicate every card.
        if !HOST_ID.is_match(&host.host_id) || !seen_hosts.insert(&host.host_id) {
            continue;
        }
        let mut seen_ids: HashSet<String> = HashSet::new();
        for raw in &host.games {
            let Some(game) = sanitize_host_game(raw) else {
                continue;
            };
            if !seen_ids.insert(game.id.clone()) {
                continue;
            }
            let info = info_for(host, &game);

            let mine = local.find(&game);
            if !mine.is_empty() {
                for i in mine {
                    add_info(&mut also_on_host, &client_games[i].id, &info);
                }
                continue;
            }
            if let Some(card) = remote_index.find(&game).first() {
                let shown = &mut games[*card];
                // One card for every host's copy (and a host's two copies): last played is the latest of them.
                raise_last_played(shown, played_on_host(host, &game, now_ms));
                if let Some(own) = shown.remote.as_ref().filter(|r| r.host_id != info.host_id) {
                    add_info(&mut also_on_host, &shown.id, own);
                    add_info(&mut also_on_host, &shown.id, &info);
                }
                continue;
            }
            remote_index.add(&game);
            games.push(to_remote_game(host, &game, info, &stamp));
        }
    }

    RemoteLibrary {
        games,
        also_on_host,
        recomp_sources: None,
        updated_at: stamp,
    }
}

/// A host-only game with this PC's own Steam Workshop answer (SteamTagsService.remote_workshop: its page asked Steam)
/// when the host sent none. The host's own true / false always wins.
pub fn with_remote_workshop(mut game: Game, workshop: Option<bool>) -> Game {
    if workshop.is_none() || game.remote.is_none() {
        return game;
    }
    let steam_tags = game.metadata.steam_tags.get_or_insert_default();
    if steam_tags.workshop.is_none() {
        steam_tags.workshop = workshop;
    }
    game
}

/// This PC's own RetroAchievements answer for a host's ROM (achievements_service.rs remote_retro).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum RemoteRetroAnswer {
    /// `{ none: true }`: the ROM has no achievements.
    None { none: bool },
    Counts {
        ra_id: i64,
        unlocked: i64,
        total: i64,
        updated_at: String,
    },
}

/// A host-only ROM with this PC's own RetroAchievements answer laid over the host's: its counts and game id, or its
/// "none" (the stat goes). The host's counts stay when this PC has no answer, and on a ROM whose counts are the host's
/// recompilation's.
pub fn with_remote_retro(mut game: Game, answer: Option<RemoteRetroAnswer>) -> Game {
    let Some(answer) = answer else {
        return game;
    };
    if game.source != SourceId::Rom || game.remote.is_none() {
        return game;
    }
    let sources = game.metadata.sources.get_or_insert_default();
    if sources
        .get(RECOMP_ACHIEVEMENTS_KEY)
        .is_some_and(|id| !id.is_empty())
    {
        return game;
    }
    let (achievements, ra_id) = match answer {
        RemoteRetroAnswer::None { .. } => (None, "none".to_string()),
        RemoteRetroAnswer::Counts {
            ra_id,
            unlocked,
            total,
            updated_at,
        } => (
            Some(GameMetadataAchievements {
                unlocked,
                total,
                updated_at,
            }),
            ra_id.to_string(),
        ),
    };
    sources.insert("retroachievements".to_string(), ra_id);
    game.metadata.achievements = achievements;
    game
}
