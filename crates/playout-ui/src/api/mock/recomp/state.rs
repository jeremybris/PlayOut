//! What the mock remembers, and everything it works out from that without waiting, emitting or calling a dep: these
//! functions run under the locks (the library first, then this state; see `RecompApi::with`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexMap;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::recomp::{
    recomp_achievements_supported, AddedRecompState, GameFileHow, GameFileNeedKind, GameFileSource,
    GameFileState, GameFileVerified, InstalledRecomp, InstalledRecompVerified, RecompAlternative,
    RecompCatalogFetchedAt, RecompCatalogStatus, RecompCloudConflict, RecompCloudState,
    RecompEntry, RecompExeChosen, RecompExeIdentified, RecompExeIdentifiedBy, RecompExecutable,
    RecompExecutableSource, RecompExecutables, RecompGameFileChoice, RecompHeldImage,
    RecompHeldState, RecompImageOffer, RecompImportChoice, RecompImportItem, RecompImportLauncher,
    RecompImportMatch, RecompOriginalImage, RecompProgress, RecompProgressPhase, RecompRelease,
    RecompRow, RecompRowOriginalImage, RecompRowRelease, RecompSaveSource, RecompSaves,
    RecompTitle, RecompUnpackedFolder, STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::recomp_play::{recomp_added_id, recomp_only_key};
use playout_shared::types::{
    Game, GameInstallSize, GameMedia, GameMetadata, GameMetadataStatus, GameRecompInfo,
    GameUserData, LaunchSpec, SourceId, TrackingSpec,
};
use regex::Regex;
use serde_json::Value;

use super::super::data::{days_ago, ROMS_ROOT};
use super::catalog::{
    catalog_entries, catalog_titles, empty_cloud, expand_template, re, releases_for, safe_folder,
    MB,
};
use super::{
    DOOM64EX, DOOM64EX_PLUS, MOCK_RECOMP_ROOT, SONIC1_DECOMP, SONIC2_DECOMP, XERENGE,
    XERENGE_UNPACKED,
};
use crate::rt;

pub(super) type GameMap = IndexMap<String, Game>;

/// `new Date(ms).toISOString()`.
pub(super) fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn now() -> String {
    iso(rt::date_now())
}

/// `Math.round`: halves go up.
pub(super) fn js_round(value: f64) -> u64 {
    (value + 0.5).floor() as u64
}

/// A JS truthiness test of an optional string: `None` for an absent or an empty one.
fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

pub(super) fn file_name_of(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

pub(super) fn is_full_path(path: &str) -> bool {
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z]:[\\/]"));
    DRIVE.is_match(path) || path.starts_with("\\\\")
}

/// Why a program is probably not the game. (A short version of the core's not_game_reason.)
fn exe_note(path: &str) -> Option<&'static str> {
    static HELPER: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:zapd|wadgen)\.exe$|extract|tool"));
    let path = path.to_lowercase();
    let mut parts: Vec<&str> = path.split(['\\', '/']).collect();
    let name = parts.pop().unwrap_or_default();
    if name.starts_with("unins") {
        return Some("Uninstaller");
    }
    if name.contains("crash") {
        return Some("Crash reporter");
    }
    if name.contains("redist") || name.contains("runtime") {
        return Some("Runtime installer");
    }
    if name.contains("setup") || name.contains("installer") {
        return Some("Setup program");
    }
    if HELPER.is_match(name) || parts.contains(&"tools") {
        return Some("Helper program");
    }
    None
}

/// Programs in an install folder (relative), beyond the one PlayOut picked.
fn exe_files(id: &str) -> Option<&'static [&'static str]> {
    (id == DOOM64EX_PLUS).then_some(&[
        "DOOM64EX-Plus.exe",
        "DOOM64EX-Plus-Vulkan.exe",
        "tools\\wadgen.exe",
        "unins000.exe",
        "crashpad_handler.exe",
    ])
}

pub(super) fn image_key(recomp_id: &str, image: &str) -> String {
    format!("{recomp_id}|{}", image.to_lowercase())
}

pub(super) fn folder_key(recomp_id: &str, folder: &str) -> String {
    format!("{recomp_id}|folder|{}", folder.to_lowercase())
}

pub(super) fn shown_title(game: &Game) -> &str {
    filled(&game.user.title_override).unwrap_or(&game.title)
}

pub(super) fn resolved_saves(record: &InstalledRecomp) -> Vec<String> {
    record
        .save_paths
        .iter()
        .map(|template| expand_template(template, &record.dir))
        .collect()
}

fn suggestions_of(record: &InstalledRecomp) -> Vec<String> {
    let in_use: Vec<String> = resolved_saves(record)
        .iter()
        .map(|path| path.to_lowercase())
        .collect();
    record
        .save_suggestions
        .iter()
        .flatten()
        .map(|template| expand_template(template, &record.dir))
        .filter(|path| !in_use.contains(&path.to_lowercase()))
        .collect()
}

pub(super) fn base_progress(id: &str) -> RecompProgress {
    RecompProgress {
        id: id.into(),
        phase: RecompProgressPhase::Queued,
        progress: None,
        bytes: None,
        total: None,
        message: None,
        warning: None,
    }
}

/// A start succeeded (the core's count_start): whether to ask now.
pub(super) fn count_start(record: &mut InstalledRecomp) -> bool {
    let exe = record.exe.as_deref().unwrap_or_default().to_lowercase();
    // The starts of this same program so far, and who identified it.
    let same = record
        .exe_identified
        .as_ref()
        .filter(|identified| identified.exe == exe);
    let by_player = record.exe_chosen == Some(RecompExeChosen::User)
        || same.is_some_and(|identified| identified.by == RecompExeIdentifiedBy::Player);
    // (Not by the player: whatever `same` holds is PlayOut's own.)
    let by = if by_player {
        RecompExeIdentifiedBy::Player
    } else {
        RecompExeIdentifiedBy::Auto
    };
    let starts = same.map_or(0, |identified| identified.starts) + 1;
    record.exe_identified = Some(RecompExeIdentified { exe, by, starts });
    starts >= STARTS_BEFORE_IMAGE_ASK
}

/// A library card for a recompilation without a game file. The callers fill in what tells them apart.
pub(super) fn recomp_card(
    id: String,
    external_id: String,
    system_id: &str,
    title: &str,
    extra: (&str, &str),
) -> Game {
    Game {
        id,
        source: SourceId::Rom,
        external_id,
        platform_id: system_id.into(),
        title: title.into(),
        sort_title: title.to_lowercase(),
        installed: false,
        owned: None,
        install_dir: None,
        exe_path: None,
        rom_path: None,
        rom_removed: None,
        launch: LaunchSpec::Emulator {
            system_id: system_id.into(),
            rom_path: String::new(),
            emulator_id: None,
        },
        tracking: TrackingSpec::Spawned,
        launch_options: None,
        launch_name: None,
        hidden: false,
        hidden_by_store: None,
        favorite: false,
        favorite_at: None,
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        last_played: None,
        play_count: 0,
        added_at: now(),
        metadata: GameMetadata::default(),
        media: GameMedia::default(),
        metadata_status: GameMetadataStatus::Done,
        user: GameUserData::default(),
        extra: Some(IndexMap::from([(
            extra.0.to_string(),
            Value::String(extra.1.to_string()),
        )])),
        remote: None,
        install_size: None,
        unknown: Default::default(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OfferState {
    Pending,
    Kept,
    Deleted,
}

/// A "Delete the original disc image?" question, by its key.
#[derive(Debug, Clone)]
pub(super) struct ImageOffer {
    pub state: OfferState,
    pub recomp_id: String,
    pub game_id: String,
    /// None: a question about the unpacked game folder only.
    pub image: Option<String>,
    pub folder: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnpackedState {
    Unpacked,
    Kept,
    Deleted,
}

/// The game folder PlayOut "unpacked" for a setup program (the core's unpacked_folders).
#[derive(Debug, Clone)]
pub(super) struct Unpacked {
    pub folder: String,
    pub total_bytes: u64,
    pub state: UnpackedState,
}

/// The card as it was, for Restore.
#[derive(Debug, Clone)]
pub(super) struct HeldBefore {
    pub rom_path: String,
    pub launch_rom_path: Option<String>,
    pub install_size: Option<GameInstallSize>,
}

/// Files moved aside for a test run. Its state is never `Interrupted` (the mock does not outlive its window).
#[derive(Debug, Clone)]
pub(super) struct MockHeld {
    pub hold_id: String,
    pub recomp_id: String,
    pub game_id: String,
    pub offer_key: String,
    pub image: Option<String>,
    pub folder: Option<String>,
    pub at: String,
    pub state: RecompHeldState,
    pub reason: Option<String>,
    pub decided_at: Option<String>,
    pub before: Option<HeldBefore>,
}

impl MockHeld {
    fn files(&self) -> Vec<String> {
        self.image
            .as_deref()
            .map(file_name_of)
            .into_iter()
            .chain(self.folder.clone())
            .collect()
    }

    /// What was moved aside, in words.
    pub fn what(&self) -> String {
        let files = self.files();
        if files.is_empty() {
            "the files".into()
        } else {
            files.join(" and ")
        }
    }
}

/// What `State::sync_own_cards` did to the library.
#[derive(Debug, Default)]
pub(super) struct OwnCards {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub updated: Vec<String>,
    pub moved_to: IndexMap<String, String>,
}

pub(super) struct State {
    pub entries: IndexMap<String, RecompEntry>,
    pub titles: IndexMap<String, RecompTitle>,
    pub releases: HashMap<String, Vec<RecompRelease>>,
    pub installed: IndexMap<String, InstalledRecomp>,
    /// Recompilations added in the browser: how far each got.
    pub added_state: HashMap<String, AddedRecompState>,
    /// The chosen version, by title key.
    pub preferred: HashMap<String, String>,
    pub progress: IndexMap<String, RecompProgress>,
    pub catalog_status: RecompCatalogStatus,
    /// Recompilations favourited in the browser (the core's RecompManifest.favorites).
    pub favorites: HashSet<String>,
    pub image_offers: IndexMap<String, ImageOffer>,
    /// By recompilation.
    pub unpacked: HashMap<String, Unpacked>,
    pub held: IndexMap<String, MockHeld>,
    pub held_seq: u32,
    /// Game-file choices made before the recomp is installed (kept here, moved into the record on install), by
    /// "<recomp id>|<need id>".
    pub picks: HashMap<String, RecompGameFileChoice>,
    /// Installs waiting for the running one: recompilation and release (TS chained them on a promise).
    pub queue: VecDeque<(String, Option<String>)>,
    /// Whether the queue is being worked through.
    pub installing: bool,
    pub import_cancelled: bool,
}

impl State {
    pub fn new(conflict: bool, pinned: bool) -> Self {
        let entries: IndexMap<String, RecompEntry> = catalog_entries()
            .into_iter()
            .map(|e| (e.id.clone(), e))
            .collect();
        let releases = entries
            .values()
            .map(|e| (e.id.clone(), releases_for(e)))
            .collect();
        let mut installed = IndexMap::new();
        for record in [
            doom64ex_plus_record(&entries[DOOM64EX_PLUS], conflict, pinned),
            xerenge_record(&entries[XERENGE]),
        ] {
            installed.insert(record.id.clone(), record);
        }
        Self {
            titles: catalog_titles()
                .into_iter()
                .map(|title| (title.key.clone(), title))
                .collect(),
            releases,
            entries,
            installed,
            added_state: HashMap::new(),
            preferred: HashMap::new(),
            progress: IndexMap::new(),
            catalog_status: RecompCatalogStatus {
                fetched_at: RecompCatalogFetchedAt {
                    decomp_buddy: Some(days_ago(0.2)),
                    recomplauncher: Some(days_ago(0.2)),
                },
                entries: 187,
                titles: 164,
                matched_games: 0,
                new_entries: None,
                offline: Vec::new(),
                refreshing: false,
            },
            favorites: HashSet::new(),
            image_offers: IndexMap::new(),
            unpacked: HashMap::from([(
                XERENGE.to_string(),
                Unpacked {
                    folder: XERENGE_UNPACKED.into(),
                    total_bytes: js_round(6.8 * 1024.0 * 1024.0 * 1024.0),
                    state: UnpackedState::Unpacked,
                },
            )]),
            held: IndexMap::new(),
            held_seq: 1,
            picks: HashMap::new(),
            queue: VecDeque::new(),
            installing: false,
            import_cancelled: false,
        }
    }

    // --- matching -----------------------------------------------------------------

    pub fn title_key_for(&self, game: &Game) -> Option<String> {
        // A recompilation's own card is its title's (kept by sync_own_cards, as the core's recomp/service.rs does).
        if let Some(own) = recomp_only_key(game) {
            return self.titles.contains_key(&own).then_some(own);
        }
        if game.source != SourceId::Rom {
            return None;
        }
        let key = format!("{}:{}", game.platform_id, shown_title(game).to_lowercase());
        self.titles.contains_key(&key).then_some(key)
    }

    pub fn title_for(&self, game: &Game) -> Option<&RecompTitle> {
        self.titles.get(&self.title_key_for(game)?)
    }

    fn installed_of(&self, title: &RecompTitle) -> Vec<String> {
        title
            .entries
            .iter()
            .filter(|id| self.installed.contains_key(*id))
            .cloned()
            .collect()
    }

    pub fn preferred_of(&self, title: &RecompTitle) -> String {
        if let Some(chosen) = self.preferred.get(&title.key) {
            if title.entries.contains(chosen) {
                return chosen.clone();
            }
        }
        title
            .entries
            .iter()
            .find(|id| self.installed.contains_key(*id))
            .or(title.entries.first())
            .cloned()
            .unwrap_or_default()
    }

    /// The title's `metadata.recomp`, with `installed` as its installed recompilations.
    fn info_of(&self, title: &RecompTitle, installed: Vec<String>) -> GameRecompInfo {
        GameRecompInfo {
            title_key: title.key.clone(),
            count: title.entries.len() as i64,
            installed,
            preferred: self.preferred_of(title),
            achievements: None,
            updated_at: now(),
        }
    }

    pub fn recomp_for_game(&self, game: &Game) -> Option<GameRecompInfo> {
        let title = self.title_for(game)?;
        Some(self.info_of(title, self.installed_of(title)))
    }

    pub fn games_for_title<'a>(&self, games: &'a GameMap, key: &str) -> Vec<&'a Game> {
        games
            .values()
            .filter(|game| self.title_key_for(game).as_deref() == Some(key))
            .collect()
    }

    /// The title's first game other than a recompilation's own card.
    fn original_of(&self, games: &GameMap, key: &str) -> Option<String> {
        self.games_for_title(games, key)
            .into_iter()
            .find(|game| recomp_only_key(game).is_none())
            .map(|game| game.id.clone())
    }

    pub fn title_of_entry(&self, id: &str) -> Option<&RecompTitle> {
        self.titles
            .values()
            .find(|title| title.entries.iter().any(|entry| entry == id))
    }

    /// Rewrites metadata.recomp on every matched game; returns the ids that changed.
    pub fn sync_metadata(&mut self, games: &mut GameMap) -> Vec<String> {
        let mut changed = Vec::new();
        let mut matched = 0;
        for game in games.values_mut() {
            if recomp_only_key(game).is_some() {
                continue;
            }
            let Some(title) = self.title_for(game) else {
                continue;
            };
            matched += 1;
            let mut info = self.info_of(title, self.installed_of(title));
            let with_ach: Vec<String> = info
                .installed
                .iter()
                .filter(|id| recomp_achievements_supported(self.entries.get(*id)))
                .cloned()
                .collect();
            if !with_ach.is_empty() {
                info.achievements = Some(with_ach);
            }
            let same = game.metadata.recomp.as_ref().is_some_and(|before| {
                before.count == info.count
                    && before.preferred == info.preferred
                    && before.installed == info.installed
                    && before.achievements.as_deref().unwrap_or_default()
                        == info.achievements.as_deref().unwrap_or_default()
            });
            if !same {
                game.metadata.recomp = Some(info);
                changed.push(game.id.clone());
            }
        }
        self.catalog_status.matched_games = matched;
        changed
    }

    /// The recompilations' own library cards, as the core does: one for each game with a recompilation installed and
    /// no card in the library; it goes once none of its recompilations is installed, or when the game itself is in
    /// the library.
    pub fn sync_own_cards(&self, games: &mut GameMap) -> OwnCards {
        let mut out = OwnCards::default();
        let mut covered: HashSet<String> = HashSet::new();
        let cards: Vec<(String, String)> = games
            .values()
            .filter_map(|game| Some((game.id.clone(), recomp_only_key(game)?)))
            .collect();
        for (id, key) in cards {
            // The original game is in the library: the card's play history moves to it (the core's absorb_game).
            if let Some(original_id) = self.original_of(games, &key) {
                let Some(card) = games.shift_remove(&id) else {
                    continue;
                };
                if let Some(original) = games.get_mut(&original_id) {
                    original.playtime_minutes += card.playtime_minutes;
                    original.play_count += card.play_count;
                    if let Some(played) = filled(&card.last_played) {
                        if filled(&original.last_played).is_none_or(|before| played > before) {
                            original.last_played = card.last_played.clone();
                        }
                    }
                    if card.favorite {
                        original.favorite = true;
                    }
                }
                out.removed.push(id.clone());
                out.moved_to.insert(id, original_id.clone());
                out.updated.push(original_id);
                continue;
            }
            let title = self.titles.get(&key);
            let made: Vec<String> = games
                .get(&id)
                .and_then(|game| game.metadata.recomp.as_ref())
                .map(|info| info.installed.clone())
                .unwrap_or_default();
            let here: Vec<String> = self
                .installed
                .keys()
                .filter(|id| title.is_some_and(|t| t.entries.contains(id)) || made.contains(id))
                .cloned()
                .collect();
            let Some(title) = title.filter(|_| !here.is_empty() && !covered.contains(&key)) else {
                games.shift_remove(&id);
                out.removed.push(id);
                continue;
            };
            covered.insert(key);
            let info = self.info_of(title, here);
            let Some(game) = games.get_mut(&id) else {
                continue;
            };
            let same = game.metadata.recomp.as_ref().is_some_and(|before| {
                before.installed == info.installed && before.preferred == info.preferred
            });
            if !same {
                game.metadata.recomp = Some(info);
                out.updated.push(id);
            }
        }
        for id in self.installed.keys() {
            let Some(title) = self.title_of_entry(id) else {
                continue;
            };
            if covered.contains(&title.key) || self.original_of(games, &title.key).is_some() {
                continue;
            }
            covered.insert(title.key.clone());
            let game = self.own_card(title);
            out.added.push(game.id.clone());
            games.insert(game.id.clone(), game);
        }
        out
    }

    fn own_card(&self, title: &RecompTitle) -> Game {
        static NOT_IN_IDS: LazyLock<Regex> = LazyLock::new(|| re(r"[^a-z0-9]+"));
        let art = |url: fn(&RecompEntry) -> &Option<String>| {
            title
                .entries
                .iter()
                .filter_map(|id| self.entries.get(id))
                .find_map(|e| filled(url(e)))
                .map(str::to_string)
        };
        let id = format!(
            "rom:{}:recomp-{}",
            title.system_id,
            NOT_IN_IDS.replace_all(&title.key, "-")
        );
        let mut game = recomp_card(
            id,
            format!("Recompilations/{}", title.key),
            &title.system_id,
            &title.game,
            ("recompOnly", &title.key),
        );
        game.metadata.recomp = Some(self.info_of(title, self.installed_of(title)));
        game.media.cover = art(|e| &e.cover_url);
        game.media.hero = art(|e| &e.hero_url);
        game
    }

    /// Added cards keep their one recompilation's installed state (the core's sync_added_cards).
    pub fn sync_added_cards(&self, games: &mut GameMap) -> Vec<String> {
        let mut changed = Vec::new();
        for game in games.values_mut() {
            let Some(id) = recomp_added_id(game) else {
                continue;
            };
            let Some(info) = game.metadata.recomp.as_mut() else {
                continue;
            };
            let installed: Vec<String> = self
                .installed
                .contains_key(&id)
                .then_some(id)
                .into_iter()
                .collect();
            if info.installed == installed {
                continue;
            }
            info.installed = installed;
            changed.push(game.id.clone());
        }
        changed
    }

    pub fn added_card_of(&self, games: &GameMap, id: &str) -> Option<String> {
        games
            .values()
            .find(|game| recomp_added_id(game).as_deref() == Some(id))
            .map(|game| game.id.clone())
    }

    // --- helpers ------------------------------------------------------------------

    pub fn require_entry(&self, id: &str) -> ApiResult<&RecompEntry> {
        self.entries
            .get(id)
            .ok_or_else(|| ApiError::new(format!("Unknown recompilation {id}")))
    }

    fn not_installed(&self, id: &str) -> ApiError {
        let name = self.entries.get(id).map_or(id, |e| e.name.as_str());
        ApiError::new(format!("{name} is not installed"))
    }

    pub fn require_installed(&self, id: &str) -> ApiResult<&InstalledRecomp> {
        self.installed.get(id).ok_or_else(|| self.not_installed(id))
    }

    pub fn require_installed_mut(&mut self, id: &str) -> ApiResult<&mut InstalledRecomp> {
        if !self.installed.contains_key(id) {
            return Err(self.not_installed(id));
        }
        // Checked just above; the error only satisfies the types.
        self.installed
            .get_mut(id)
            .ok_or_else(|| ApiError::new(format!("{id} is not installed")))
    }

    /// The name shown for `id`, or `fallback` for one the catalog does not list.
    pub fn name_or<'a>(&'a self, id: &str, fallback: &'a str) -> &'a str {
        self.entries.get(id).map_or(fallback, |e| e.name.as_str())
    }

    pub fn busy(&self, id: &str) -> bool {
        self.progress.get(id).is_some_and(|p| {
            !matches!(
                p.phase,
                RecompProgressPhase::Done | RecompProgressPhase::Failed
            )
        })
    }

    pub fn require_idle(&self, id: &str) -> ApiResult<()> {
        if self.busy(id) {
            return Err(ApiError::new("It is installing; wait until it finishes."));
        }
        Ok(())
    }

    // --- the program it starts (the core's recomp/executables.rs) -----------------------------

    pub fn executables_view(&self, id: &str) -> ApiResult<RecompExecutables> {
        let record = self.require_installed(id)?;
        let exe = filled(&record.exe);
        let user = record.exe_chosen == Some(RecompExeChosen::User) && exe.is_some();
        let auto = if user {
            record.auto_exe.as_ref().unwrap_or(&None)
        } else {
            &record.exe
        };
        let full = |path: &str| {
            if is_full_path(path) {
                path.to_string()
            } else {
                format!("{}\\{path}", record.dir)
            }
        };
        let files: Vec<&str> = match exe_files(id) {
            Some(files) => files.to_vec(),
            None => filled(auto)
                .filter(|path| !is_full_path(path))
                .into_iter()
                .collect(),
        };
        let same = |path: &str, other: Option<&str>| {
            other.is_some_and(|other| full(path).to_lowercase() == full(other).to_lowercase())
        };
        let (games, others): (Vec<&str>, Vec<&str>) =
            files.into_iter().partition(|path| exe_note(path).is_none());
        let candidates = games
            .into_iter()
            .chain(others)
            .map(|path| RecompExecutable {
                path: path.to_string(),
                full: full(path),
                note: exe_note(path).map(str::to_string),
                current: same(path, exe),
                auto: same(path, filled(auto)),
            })
            .collect();
        Ok(RecompExecutables {
            id: id.into(),
            dir: record.dir.clone(),
            current: record.exe.clone(),
            current_full: exe.map(full),
            source: if user {
                RecompExecutableSource::User
            } else {
                RecompExecutableSource::Auto
            },
            auto: auto.clone(),
            outside: exe.is_some_and(is_full_path),
            missing: false,
            candidates,
            truncated: false,
        })
    }

    /// Choose the program (`None`: Automatic). Returns the line for the log.
    pub fn set_executable(&mut self, id: &str, path: Option<&str>) -> ApiResult<String> {
        self.require_installed(id)?;
        self.require_idle(id)?;
        let record = self.require_installed_mut(id)?;
        match path {
            None => {
                // Automatic: the player accepted PlayOut's pick, so UP no longer asks (the core's automatic_exe).
                if record.exe_chosen == Some(RecompExeChosen::User) {
                    record.exe = record.auto_exe.clone().flatten();
                }
                record.exe_chosen = Some(RecompExeChosen::Confirmed);
                record.auto_exe = None;
            }
            Some(path) => {
                if !path.to_lowercase().ends_with(".exe") {
                    return Err(ApiError::new(format!(
                        "{path} is not a program (.exe file)."
                    )));
                }
                let known = exe_files(id).unwrap_or_default();
                if !is_full_path(path)
                    && !known.contains(&path)
                    && record.exe.as_deref() != Some(path)
                {
                    return Err(ApiError::new(format!(
                        "{}\\{path} was not found.",
                        record.dir
                    )));
                }
                if record.exe_chosen != Some(RecompExeChosen::User) {
                    record.auto_exe = Some(record.exe.take());
                }
                record.exe = Some(path.to_string());
                record.exe_chosen = Some(RecompExeChosen::User);
            }
        }
        // The player identified the program: the disc image question waits for its third start (its starts so far
        // count).
        if let Some(exe) = filled(&record.exe).map(str::to_lowercase) {
            let starts = record
                .exe_identified
                .as_ref()
                .filter(|identified| identified.exe == exe)
                .map_or(0, |identified| identified.starts);
            record.exe_identified = Some(RecompExeIdentified {
                exe,
                by: RecompExeIdentifiedBy::Player,
                starts,
            });
        }
        Ok(format!(
            "recomp {id} starts {}{}",
            record.exe.as_deref().unwrap_or("nothing"),
            if path.is_none() { " (automatic)" } else { "" }
        ))
    }

    // --- "Delete the original disc image?" ----------------------------------------------------------------------------

    /// Why the recompilation still needs the game's ROM (the core's image_needed): a game file it is started with
    /// (the ROM, or a folder holding it), or a game file it needs is not chosen yet; else None.
    pub fn image_needed(&self, games: &GameMap, e: &RecompEntry, game: &Game) -> Option<String> {
        let rom = filled(&game.rom_path).map(str::to_lowercase);
        let states = self.game_file_states(games, e, &game.id);
        let reads = states.iter().any(|state| {
            let (Some(path), Some(rom)) = (filled(&state.path), &rom) else {
                return false;
            };
            if !matches!(
                state.need.how,
                GameFileHow::Flag | GameFileHow::Env | GameFileHow::Folder
            ) {
                return false;
            }
            let path = path.to_lowercase();
            let path = path.trim_end_matches(['\\', '/']);
            rom.strip_prefix(path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['\\', '/']))
        });
        if reads {
            return Some(format!("{} reads it at every start", e.name));
        }
        if states.iter().any(|state| !state.ready) {
            return Some(format!(
                "{} still needs its game files (pick them on the Recompilation page first)",
                e.name
            ));
        }
        None
    }

    /// The setup program is still what starts it (the core's is_installer_record): nothing it installs from may go.
    pub fn still_setup(&self, id: &str) -> bool {
        let Some(record) = self.installed.get(id) else {
            return false;
        };
        if !self.entries.get(id).is_some_and(|e| e.installer) {
            return false;
        }
        !(record.exe_chosen == Some(RecompExeChosen::User)
            && filled(&record.exe).is_some()
            && Some(&record.exe) != record.auto_exe.as_ref())
    }

    /// The folder unpacked for `id`, once it may go (the core's unpacked_folder_use in short: once the game is
    /// installed away from it).
    pub fn folder_of(&self, id: &str) -> Option<RecompUnpackedFolder> {
        let unpacked = self.unpacked.get(id)?;
        let record = self.installed.get(id)?;
        if unpacked.state == UnpackedState::Deleted
            || self.still_setup(id)
            || record.exe_identified.is_none()
        {
            return None;
        }
        let program = record.exe.as_deref().unwrap_or_default().to_lowercase();
        let folder = unpacked.folder.to_lowercase();
        // The folder it lies in (`<folder's parent>\`): the game's other files are beside it.
        let parent = match folder.rsplit_once('\\') {
            Some((parent, name)) if !name.is_empty() => parent,
            _ => folder.as_str(),
        };
        if !is_full_path(&program) || program.starts_with(&format!("{parent}\\")) {
            return None;
        }
        Some(RecompUnpackedFolder {
            path: unpacked.folder.clone(),
            total_bytes: Some(unpacked.total_bytes),
            kept: unpacked.state == UnpackedState::Kept,
        })
    }

    pub fn offer_view(&self, games: &GameMap, key: &str) -> Option<RecompImageOffer> {
        let offer = self.image_offers.get(key)?;
        let game = games.get(&offer.game_id)?;
        let folder = offer.folder.as_deref().and_then(|asked| {
            self.folder_of(&offer.recomp_id)
                .filter(|found| found.path.to_lowercase() == asked.to_lowercase())
        });
        let image = offer
            .image
            .as_deref()
            .filter(|image| game.rom_path.as_deref() == Some(*image) && game.rom_removed.is_none());
        if image.is_none() && folder.is_none() {
            return None;
        }
        let file_name = image.map(file_name_of);
        Some(RecompImageOffer {
            key: key.into(),
            recomp_id: offer.recomp_id.clone(),
            recomp_name: self.name_or(&offer.recomp_id, &offer.recomp_id).into(),
            game_id: game.id.clone(),
            game_title: shown_title(game).into(),
            files: file_name.iter().cloned().collect(),
            total_bytes: file_name.is_some().then_some(512 * MB),
            file_name,
            folder,
            at: offer.at.clone(),
        })
    }

    pub fn pending_offers(&self, games: &GameMap) -> Vec<RecompImageOffer> {
        self.image_offers
            .iter()
            .filter(|(_, offer)| offer.state == OfferState::Pending)
            .filter_map(|(key, _)| self.offer_view(games, key))
            .collect()
    }

    /// Ask about what `id` no longer needs; true when a question was added.
    pub fn offer_images(&mut self, games: &GameMap, id: &str) -> bool {
        let Some(e) = self.entries.get(id) else {
            return false;
        };
        if !self.installed.contains_key(id) || self.still_setup(id) {
            return false;
        }
        let of_this = |game: &Game| {
            self.title_for(game)
                .is_some_and(|title| title.entries.iter().any(|entry| entry == id))
        };
        let mut asked: Vec<(String, ImageOffer)> = Vec::new();
        for game in games.values() {
            let Some(image) = filled(&game.rom_path) else {
                continue;
            };
            if game.source != SourceId::Rom
                || !game.installed
                || game.remote.is_some()
                || game.rom_removed.is_some()
                || !of_this(game)
            {
                continue;
            }
            let key = image_key(id, image);
            if self.image_offers.contains_key(&key)
                || asked.iter().any(|(other, _)| *other == key)
                || self.image_needed(games, e, game).is_some()
            {
                continue;
            }
            asked.push((
                key,
                ImageOffer {
                    state: OfferState::Pending,
                    recomp_id: id.into(),
                    game_id: game.id.clone(),
                    image: Some(image.to_string()),
                    folder: None,
                    at: now(),
                },
            ));
        }
        let folder = self
            .folder_of(id)
            .filter(|_| {
                self.unpacked
                    .get(id)
                    .is_some_and(|unpacked| unpacked.state == UnpackedState::Unpacked)
            })
            .map(|folder| folder.path)
            .filter(|folder| {
                !self.image_offers.values().any(|offer| {
                    offer.state == OfferState::Pending
                        && offer
                            .folder
                            .as_ref()
                            .is_some_and(|other| other.to_lowercase() == folder.to_lowercase())
                })
            });
        if let Some(folder) = folder {
            if let Some((_, first)) = asked.first_mut() {
                first.folder = Some(folder);
            } else if let Some(game) = games.values().find(|game| of_this(game)) {
                asked.push((
                    folder_key(id, &folder),
                    ImageOffer {
                        state: OfferState::Pending,
                        recomp_id: id.into(),
                        game_id: game.id.clone(),
                        image: None,
                        folder: Some(folder),
                        at: now(),
                    },
                ));
            }
        }
        let added = !asked.is_empty();
        self.image_offers.extend(asked);
        added
    }

    // --- The test run after Delete (the core's held_files.rs) ----------------------------------------------------------

    fn held_view(&self, games: &GameMap, held: &MockHeld) -> RecompHeldImage {
        RecompHeldImage {
            hold_id: held.hold_id.clone(),
            recomp_id: held.recomp_id.clone(),
            recomp_name: self.name_or(&held.recomp_id, &held.recomp_id).into(),
            game_id: held.game_id.clone(),
            game_title: games
                .get(&held.game_id)
                .map_or(held.game_id.as_str(), shown_title)
                .into(),
            file_name: held.image.as_deref().map(file_name_of),
            files: held.files(),
            folder: held.folder.clone(),
            state: held.state,
            reason: held.reason.clone(),
            at: held.at.clone(),
            decided_at: held.decided_at.clone(),
        }
    }

    pub fn held_list(&self, games: &GameMap) -> Vec<RecompHeldImage> {
        let mut list: Vec<&MockHeld> = self.held.values().collect();
        // ISO times: their text order is their time order.
        list.sort_by(|a, b| a.at.cmp(&b.at));
        list.into_iter()
            .map(|held| self.held_view(games, held))
            .collect()
    }

    // --- releases and updates -------------------------------------------------------------------

    pub fn releases_of(&self, id: &str) -> &[RecompRelease] {
        self.releases.get(id).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn latest_stable(&self, id: &str, installed_tag: Option<&str>) -> Option<&RecompRelease> {
        let list = self.releases_of(id);
        let prerelease_ok = list
            .iter()
            .find(|r| Some(r.tag.as_str()) == installed_tag)
            .is_some_and(|r| r.prerelease);
        list.iter()
            .find(|r| r.asset.is_some() && (prerelease_ok || !r.prerelease))
    }

    /// The project's newest release with a Windows download (a full release, else a pre-release), as the core's.
    pub fn newest_of(&self, id: &str) -> Option<&RecompRelease> {
        let list = self.releases_of(id);
        list.iter()
            .find(|r| r.asset.is_some() && !r.prerelease)
            .or_else(|| list.iter().find(|r| r.asset.is_some()))
    }

    /// The pin a chosen release leaves: its tag when a newer release has a Windows download (the core's pin_for).
    pub fn pin_of(&self, id: &str, tag: &str) -> Option<String> {
        let newest = &self.newest_of(id)?.tag;
        let list = self.releases_of(id);
        let newest_at = list.iter().position(|r| r.tag == *newest);
        let at = list.iter().position(|r| r.tag == tag);
        // (An unknown tag, None here and -1 in the original, is before every release: never pinned.)
        (at > newest_at).then(|| tag.to_string())
    }

    pub fn update_of(&self, id: &str) -> Option<String> {
        let record = self.installed.get(id)?;
        // Pinned to an older release: no update is offered until Back to latest.
        if filled(&record.pinned_tag).is_some() {
            return None;
        }
        let latest = self.latest_stable(id, Some(&record.tag))?;
        // Never offer an older release than the installed one (nor the installed one itself).
        let at = |tag: &str| {
            self.releases_of(id)
                .iter()
                .position(|r| r.tag == tag)
                .unwrap_or(usize::MAX)
        };
        (at(&latest.tag) < at(&record.tag)).then(|| latest.tag.clone())
    }

    pub fn all_updates(&self) -> IndexMap<String, String> {
        self.installed
            .keys()
            .filter_map(|id| Some((id.clone(), self.update_of(id)?)))
            .collect()
    }

    // --- game files ----------------------------------------------------------------------------

    pub fn game_file_states(
        &self,
        games: &GameMap,
        e: &RecompEntry,
        game_id: &str,
    ) -> Vec<GameFileState> {
        let record = self.installed.get(&e.id);
        let library = library_files_for(games, game_id);
        e.needs
            .iter()
            .map(|need| {
                let of_formats = |path: &str| {
                    let path = path.to_lowercase();
                    need.formats.iter().any(|format| path.ends_with(format))
                };
                let choice = record
                    .and_then(|record| record.game_files.get(&need.id))
                    .or_else(|| self.picks.get(&format!("{}|{}", e.id, need.id)))
                    .cloned()
                    .or_else(|| {
                        if need.kind != GameFileNeedKind::Game {
                            return None;
                        }
                        let found = library
                            .iter()
                            .find(|path| need.formats.is_empty() || of_formats(path))?;
                        Some(RecompGameFileChoice {
                            path: found.clone(),
                            source: GameFileSource::Library,
                        })
                    });
                let path = choice.as_ref().map(|choice| choice.path.clone());
                let used = filled(&path);
                let verified = used.map(|path| {
                    if need.hashes.is_empty() {
                        GameFileVerified::Unverified
                    } else if of_formats(path) {
                        GameFileVerified::Match
                    } else {
                        GameFileVerified::Mismatch
                    }
                });
                let ready = need.optional
                    || matches!(need.how, GameFileHow::Self_ | GameFileHow::None)
                    || used.is_some();
                GameFileState {
                    need: need.clone(),
                    path,
                    source: choice.map(|choice| choice.source),
                    verified,
                    ready,
                }
            })
            .collect()
    }

    pub fn set_choice(
        &mut self,
        games: &GameMap,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
        source: GameFileSource,
    ) -> ApiResult<Vec<GameFileState>> {
        let e = self.require_entry(recomp_id)?.clone();
        if !e.needs.iter().any(|need| need.id == need_id) {
            return Err(ApiError::new(format!("Unknown game file {need_id}")));
        }
        let key = format!("{recomp_id}|{need_id}");
        let record = self.installed.get_mut(recomp_id);
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            let choice = RecompGameFileChoice {
                path: path.into(),
                source,
            };
            if let Some(record) = record {
                record.game_files.insert(need_id.into(), choice.clone());
            }
            self.picks.insert(key, choice);
        } else {
            self.picks.remove(&key);
            if let Some(record) = record {
                record.game_files.shift_remove(need_id);
            }
        }
        Ok(self.game_file_states(games, &e, game_id))
    }

    // --- settings rows ------------------------------------------------------------

    pub fn copies_of(&self, id: &str, saves_root: &str) -> String {
        let folder = self.entries.get(id).map(safe_folder).unwrap_or_default();
        format!("{saves_root}\\{folder}")
    }

    pub fn saves_of(&self, id: &str, saves_root: &str) -> ApiResult<RecompSaves> {
        let record = self.require_installed(id)?;
        Ok(RecompSaves {
            templates: record.save_paths.clone(),
            resolved: resolved_saves(record),
            source: record.save_source,
            suggestions: suggestions_of(record),
            saves_dir: self.copies_of(id, saves_root),
            cloud: record.cloud.clone(),
        })
    }

    /// Settings › Recompilations' rows. (Every installed recompilation has its catalog entry: Remove keeps it.)
    pub fn rows(&self, games: &GameMap, saves_root: &str) -> Vec<RecompRow> {
        self.installed
            .values()
            .filter_map(|record| {
                let e = self.entries.get(&record.id)?;
                Some(self.row(games, e, record, saves_root))
            })
            .collect()
    }

    fn row(
        &self,
        games: &GameMap,
        e: &RecompEntry,
        record: &InstalledRecomp,
        saves_root: &str,
    ) -> RecompRow {
        let id = &record.id;
        let title = self.title_of_entry(id);
        let title_games = title
            .map(|title| self.games_for_title(games, &title.key))
            .unwrap_or_default();
        RecompRow {
            entry: e.clone(),
            installed: record.clone(),
            game_ids: title_games.iter().map(|game| game.id.clone()).collect(),
            update: self.update_of(id),
            release: Some(RecompRowRelease {
                prerelease: self
                    .releases_of(id)
                    .iter()
                    .find(|r| r.tag == record.tag)
                    .is_some_and(|r| r.prerelease),
                latest: self.newest_of(id).map(|r| r.tag.clone()),
            }),
            alternatives: title
                .into_iter()
                .flat_map(|title| &title.entries)
                .filter(|other| *other != id)
                .map(|other| RecompAlternative {
                    id: other.clone(),
                    name: self.name_or(other, other).into(),
                    installed: self.installed.contains_key(other),
                })
                .collect(),
            resolved_save_paths: resolved_saves(record),
            saves_dir: self.copies_of(id, saves_root),
            save_suggestions: suggestions_of(record),
            // "Delete…" (the core's original_image_of_row): the first matched game with something to go.
            original_image: title_games.iter().find_map(|game| {
                Some(RecompRowOriginalImage {
                    image: self.original_image_for(games, game, id)?,
                    game_id: game.id.clone(),
                })
            }),
        }
    }

    /// The Recompilation page's "Delete…" section (the core's original_image_of): the image and/or the unpacked
    /// folder.
    pub fn original_image_of(
        &self,
        games: &GameMap,
        game: &Game,
        title: &RecompTitle,
    ) -> Option<RecompOriginalImage> {
        std::iter::once(&self.preferred_of(title))
            .chain(&title.entries)
            .find_map(|id| self.original_image_for(games, game, id))
    }

    /// What of `game` installed recompilation `id` lets go: its disc image and/or the folder unpacked for it.
    fn original_image_for(
        &self,
        games: &GameMap,
        game: &Game,
        id: &str,
    ) -> Option<RecompOriginalImage> {
        if !self.installed.contains_key(id) {
            return None;
        }
        let e = self.entries.get(id)?;
        let image = filled(&game.rom_path).filter(|_| {
            game.rom_removed.is_none()
                && !self.still_setup(id)
                && self.image_needed(games, e, game).is_none()
        });
        let folder = self.folder_of(id);
        if image.is_none() && folder.is_none() {
            return None;
        }
        Some(RecompOriginalImage {
            recomp_id: id.into(),
            file_name: image.map(file_name_of),
            kept: image.is_some_and(|image| {
                self.image_offers
                    .get(&image_key(id, image))
                    .is_some_and(|offer| offer.state == OfferState::Kept)
            }),
            folder,
        })
    }

    // --- Import (the core's recomp/import.rs, import_run.rs) -----------------------------------------------------------
    // The picked folders always "hold" the same five app folders: Doom64EX from a RecompLauncher library (matched by
    // its app id), the Sonic decompilation from Decomp Buddy (a multi-game repository: pick Sonic 1 or 2), Xerenge
    // from Quiver Launcher (installed in PlayOut already), an app nothing matched (pick one or skip) and one whose
    // program is running (refused).

    pub fn import_choice(&self, e: &RecompEntry) -> RecompImportChoice {
        RecompImportChoice {
            id: e.id.clone(),
            name: e.name.clone(),
            game: e.game.clone(),
            console: e.console.clone(),
            installed: self.installed.contains_key(&e.id),
            target: format!("{MOCK_RECOMP_ROOT}\\{}", safe_folder(e)),
            target_taken: false,
        }
    }

    pub fn import_items(&self) -> Vec<RecompImportItem> {
        const UNKNOWN: &str = "Version unknown: PlayOut offers the newest release as an update.";
        let choices = |ids: &[&str]| -> Vec<RecompImportChoice> {
            ids.iter()
                .filter_map(|id| self.entries.get(*id))
                .map(|e| self.import_choice(e))
                .collect()
        };
        vec![
            RecompImportItem {
                folder: "C:\\Recomp Library\\doom64ex".into(),
                name: "Doom 64".into(),
                launcher: RecompImportLauncher::Recomplauncher,
                bytes: Some(41 * MB),
                match_: RecompImportMatch::LauncherId,
                recomp_id: Some(DOOM64EX.into()),
                choices: choices(&[DOOM64EX]),
                version: None,
                blocked: None,
                notes: vec![UNKNOWN.into()],
            },
            RecompImportItem {
                folder: "C:\\Users\\Player\\Games\\Decomp Buddy\\Sonic the Hedgehog 2 - Genesis".into(),
                name: "Sonic the Hedgehog 2".into(),
                launcher: RecompImportLauncher::Decompbuddy,
                bytes: Some(18 * MB),
                match_: RecompImportMatch::Repo,
                recomp_id: None,
                choices: choices(&[SONIC2_DECOMP, SONIC1_DECOMP]),
                version: Some("v1.3.2".into()),
                blocked: None,
                notes: Vec::new(),
            },
            RecompImportItem {
                folder: "C:\\Users\\Player\\Desktop\\Quiver Launcher\\apps\\BurnoutRevenge-Xerenge".into(),
                name: "Burnout Revenge".into(),
                launcher: RecompImportLauncher::Quiver,
                bytes: Some(12 * MB),
                match_: RecompImportMatch::Repo,
                recomp_id: Some(XERENGE.into()),
                choices: choices(&[XERENGE]),
                version: Some("v1.0.4".into()),
                blocked: None,
                notes: vec![
                    "Only the setup program is in this folder: after the import, choose the installed game's program \
                     on its Recompilation page."
                        .into(),
                ],
            },
            RecompImportItem {
                folder: "C:\\Recomp Library\\metroidprime2port".into(),
                name: "metroidprime2port".into(),
                launcher: RecompImportLauncher::Recomplauncher,
                bytes: Some(230 * MB),
                match_: RecompImportMatch::None,
                recomp_id: None,
                choices: Vec::new(),
                version: None,
                blocked: None,
                notes: vec![UNKNOWN.into()],
            },
            RecompImportItem {
                folder: "C:\\Users\\Player\\Desktop\\Quiver Launcher\\apps\\Skate-Skate1Recompiled".into(),
                name: "Skate".into(),
                launcher: RecompImportLauncher::Quiver,
                bytes: Some(3100 * MB),
                match_: RecompImportMatch::None,
                recomp_id: None,
                choices: Vec::new(),
                version: Some("v0.2.0".into()),
                blocked: Some("skate1.exe is running from this folder: close it first.".into()),
                notes: Vec::new(),
            },
        ]
    }
}

/// The game files the library has for a game: its ROM.
pub(super) fn library_files_for(games: &GameMap, game_id: &str) -> Vec<String> {
    let Some(game) = games.get(game_id).filter(|game| game.rom_removed.is_none()) else {
        return Vec::new();
    };
    let rom = match (&game.rom_path, &game.launch) {
        (Some(path), _) => Some(path),
        (None, LaunchSpec::Emulator { rom_path, .. }) => Some(rom_path),
        _ => None,
    };
    rom.filter(|path| !path.is_empty())
        .cloned()
        .into_iter()
        .collect()
}

/// Doom64EX+ is installed one release behind (an update shows), with its saves copied to the Emulation folder.
fn doom64ex_plus_record(e: &RecompEntry, conflict: bool, pinned: bool) -> InstalledRecomp {
    InstalledRecomp {
        id: e.id.clone(),
        dir: format!("{MOCK_RECOMP_ROOT}\\{}", safe_folder(e)),
        tag: "v4.0.0.3".into(),
        published_at: Some(days_ago(64.0)),
        asset: "DOOM64EX-Plus-4.0.0.3-win64.zip".into(),
        download_bytes: 27 * MB,
        disk_bytes: Some(96 * MB),
        sha256: "5f0a3c9e1b7d4a2c8e6f0b1d3a5c7e9f1b3d5f7a9c1e3b5d7f9a1c3e5b7d9f1a".into(),
        verified: InstalledRecompVerified::Scanned,
        exe: Some("DOOM64EX-Plus.exe".into()),
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: days_ago(64.0),
        updated_at: days_ago(64.0),
        release_files: vec![
            "doom64ex-plus.exe".into(),
            "doom64ex-plus.wad".into(),
            "sdl2.dll".into(),
        ],
        auto_update: false,
        game_files: IndexMap::from([(
            "game".to_string(),
            RecompGameFileChoice {
                path: format!("{ROMS_ROOT}\\n64\\Doom 64 (USA).z64"),
                source: GameFileSource::Library,
            },
        )]),
        save_paths: vec!["%APPDATA%\\doom64ex-plus".into()],
        save_source: Some(RecompSaveSource::Catalog),
        save_suggestions: Some(vec!["{documents}\\My Games\\DOOM 64".into()]),
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: RecompCloudState {
            synced_hash: Some("h1".into()),
            local_hash: Some("h1".into()),
            synced_at: Some(days_ago(3.0)),
            conflict: conflict.then(|| RecompCloudConflict {
                local_at: days_ago(1.0),
                cloud_at: days_ago(0.5),
                cloud_device: "LIVING-ROOM-PC".into(),
                gone: None,
            }),
            ..empty_cloud()
        },
        prev_tag: Some("v4.0.0.2".into()),
        pinned_tag: pinned.then(|| "v4.0.0.3".into()),
        imported: None,
    }
}

/// Xerenge's setup ran (PlayOut unpacked the disc for it first) and installed the game in C:\Games, away from the
/// unpacked folder; the player chose that program, so the disc image and the unpacked folder may both go.
fn xerenge_record(e: &RecompEntry) -> InstalledRecomp {
    InstalledRecomp {
        id: e.id.clone(),
        dir: format!("{MOCK_RECOMP_ROOT}\\{}", safe_folder(e)),
        tag: "v0.9.0".into(),
        published_at: Some(days_ago(20.0)),
        asset: "xerenge-0.9.0-windows-setup.exe".into(),
        download_bytes: 84 * MB,
        disk_bytes: Some(84 * MB),
        sha256: format!("{:0<64}", "7c1e"),
        verified: InstalledRecompVerified::Github,
        exe: Some("C:\\Games\\Burnout Revenge\\bin\\burnout.exe".into()),
        exe_chosen: Some(RecompExeChosen::User),
        auto_exe: Some(Some("xerenge-0.9.0-windows-setup.exe".into())),
        exe_identified: Some(RecompExeIdentified {
            exe: "c:\\games\\burnout revenge\\bin\\burnout.exe".into(),
            by: RecompExeIdentifiedBy::Player,
            starts: 1,
        }),
        image_ask_after: None,
        installed_at: days_ago(20.0),
        updated_at: days_ago(20.0),
        release_files: vec!["xerenge-0.9.0-windows-setup.exe".into()],
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: Vec::new(),
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: empty_cloud(),
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}
