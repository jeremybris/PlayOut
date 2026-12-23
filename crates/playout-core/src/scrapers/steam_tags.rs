// Steam user tags ("Roguelike", "Souls-like", "Great Soundtrack") for the library, in the background. Keyless Steam
// Web API: IStoreBrowseService/GetItems gives up to 20 tag ids per app, strongest first, for 100 apps per request;
// IStoreService/GetTagList names them. Steam games use their own app id; games from other stores use the Steam app
// matched for them (install sizes), else the Steam game with exactly their title.
//
// Kept in `metadata.steamTags`, apart from `metadata.tags`: the text scrapers write that field (Steam's feature
// categories, IGDB themes, age ratings) and a forced refresh replaces it, which would lose the user tags.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Datelike};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataSteamTags, Settings, SourceId, SteamControls,
    SteamControlsController, SteamControlsVr,
};
use playout_shared::web_viewer::steam_links_app_id;
use serde_json::{json, Value};
use tokio::runtime::Handle;

use super::http::{build_url, http_json, HttpOptions, RateLimiter};
use super::steam_store::{describe_error, paced, parse_positive_id, steam_app_id_of};
use super::store_sizes::{same_game_key, steam_app_id_by_title};
use crate::achievements::gog::js::{js_date_parse, to_iso_string};
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::store::settings_store::SettingsStore;
use crate::util::text::js_trim;

const GET_ITEMS: &str = "https://api.steampowered.com/IStoreBrowseService/GetItems/v1";
const GET_TAG_LIST: &str = "https://api.steampowered.com/IStoreService/GetTagList/v1/";
/// Apps per GetItems request: 200 still fits the URL limit (300 does not); 100 leaves room.
pub const STEAM_TAGS_BATCH: usize = 100;
/// Tags kept per game: all Steam returns (its top 20).
const MAX_TAGS: usize = 20;
/// Tags are re-read after this long (players keep voting).
pub const STEAM_TAGS_REFRESH_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// A game with no Steam app (or no tags) is looked for again after this long.
pub const STEAM_TAGS_MISS_RETRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// The tag-name list is read again after this long.
const TAG_LIST_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// After Steam stops answering, the pass waits this long before carrying on.
const PAUSE_AFTER_FAILURES_MS: u64 = 15 * 60 * 1000;
const FAILURES_BEFORE_PAUSE: u32 = 3;

/// Sources whose games are never on Steam: ROMs, games the user added by hand.
fn never_on_steam(source: SourceId) -> bool {
    matches!(source, SourceId::Rom | SourceId::Manual)
}

static LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(paced(0.5), 1.0));
/// Title searches share store_sizes' storesearch limiter with the install sizes; this one keeps the tags' share
/// of Steam's store allowance (about 200 calls per 5 minutes, shared with appdetails) to 60 per 5 minutes.
static SEARCH_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(paced(0.2), 1.0));

pub type SteamTagsRecord = GameMetadataSteamTags;

fn request_options() -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(20_000),
        retries: Some(1),
        ..HttpOptions::default()
    }
}

/// A number field as an id.
fn id_of(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
}

/// The entries of the list at `pointer`; none when it is not there.
fn list_at<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Tag id -> English name.
pub async fn fetch_steam_tag_names() -> anyhow::Result<HashMap<i64, String>> {
    LIMITER.take().await;
    let body: Value = http_json(
        &build_url(GET_TAG_LIST, &[("language", "english".into())])?,
        None,
        request_options(),
    )
    .await?;
    let mut names = HashMap::new();
    for tag in list_at(&body, "/response/tags") {
        let name = tag.get("name").and_then(Value::as_str).map(js_trim);
        if let (Some(id), Some(name)) = (id_of(tag.get("tagid")), name) {
            if !name.is_empty() {
                names.insert(id, name.to_string());
            }
        }
    }
    if names.is_empty() {
        anyhow::bail!("Steam returned no tag names");
    }
    Ok(names)
}

/// One app as GetItems describes it: its tag ids, strongest first, and the year the game first came out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamTagItem {
    pub tag_ids: Vec<i64>,
    pub year: Option<i32>,
    /// Controller and VR support (absent when Steam did not say, as for an app it does not show).
    pub controls: Option<SteamControls>,
    /// Steam lists Valve Anti-Cheat for the app (absent when Steam did not show the app).
    pub vac: Option<bool>,
    /// Steam lists the Steam Workshop for the app (absent when Steam did not show the app).
    pub workshop: Option<bool>,
}

/// Steam's controller categories (store "Full / Partial Controller Support").
const FULL_CONTROLLER: i64 = 28;
const PARTIAL_CONTROLLER: i64 = 18;
/// Steam's feature category "Valve Anti-Cheat enabled".
const VALVE_ANTI_CHEAT: i64 = 8;
/// Steam's feature category "Steam Workshop".
const STEAM_WORKSHOP: i64 = 30;

/// Whether the id list at `pointer` has `id` (false when it is no list).
fn lists_id(item: &Value, pointer: &str, id: i64) -> bool {
    list_at(item, pointer)
        .iter()
        .any(|entry| entry.as_f64() == Some(id as f64))
}

/// Whether an app's GetItems entry lists Valve Anti-Cheat.
pub fn vac_of(item: &Value) -> bool {
    lists_id(item, "/categories/feature_categoryids", VALVE_ANTI_CHEAT)
}

/// Whether an app's GetItems entry lists the Steam Workshop (the game page's Workshop link).
pub fn workshop_of(item: &Value) -> bool {
    lists_id(item, "/categories/feature_categoryids", STEAM_WORKSHOP)
}

/// An app's controller and VR support from its GetItems entry (`categories.controller_categoryids`: 28 full
/// controller support, 18 partial; `platforms.vr_support`: `vrhmd` (a headset works), `vrhmd_only` (needed), one flag
/// per headset).
pub fn controls_of(item: &Value) -> SteamControls {
    let controller = |id| lists_id(item, "/categories/controller_categoryids", id);
    let flags = item
        .pointer("/platforms/vr_support")
        .and_then(Value::as_object);
    let yes = Value::Bool(true);
    // Touch (SteamControls.touch, Filters > Controls > Touch) is not set: Steam's GetItems has no touch flag. A future
    // source of touch support sets touch: 'supported' on the controls it returns.
    SteamControls {
        controller: if controller(FULL_CONTROLLER) {
            Some(SteamControlsController::Full)
        } else if controller(PARTIAL_CONTROLLER) {
            Some(SteamControlsController::Partial)
        } else {
            None
        },
        vr: flags.and_then(|flags| {
            if flags.get("vrhmd_only") == Some(&yes) {
                Some(SteamControlsVr::Only)
            } else {
                flags
                    .values()
                    .any(|flag| *flag == yes)
                    .then_some(SteamControlsVr::Supported)
            }
        }),
        ..SteamControls::default()
    }
}

fn year_of_unix(seconds: Option<&Value>) -> Option<i32> {
    let seconds = seconds?.as_f64().filter(|seconds| *seconds > 0.0)?;
    Some(DateTime::from_timestamp_millis((seconds * 1000.0) as i64)?.year())
}

/// Tags (and release year) per app id. An app Steam does not know (or that has no tags) has no tag ids when Steam
/// answered for it, and is absent when Steam left it out.
pub async fn fetch_steam_tag_ids(app_ids: &[i64]) -> anyhow::Result<HashMap<i64, SteamTagItem>> {
    let mut out = HashMap::new();
    if app_ids.is_empty() {
        return Ok(out);
    }
    LIMITER.take().await;
    let input = json!({
        "ids": app_ids.iter().map(|appid| json!({ "appid": appid })).collect::<Vec<_>>(),
        "context": { "language": "english", "country_code": "US" },
        "data_request": { "include_tag_count": MAX_TAGS, "include_release": true, "include_platforms": true }
    });
    let body: Value = http_json(
        &build_url(GET_ITEMS, &[("input_json", input.to_string().into())])?,
        None,
        request_options(),
    )
    .await?;
    for item in list_at(&body, "/response/store_items") {
        // `id` is the id asked for; `appid` is 0 for an app Steam does not show.
        let Some(id) = id_of(item.get("id")).filter(|id| app_ids.contains(id)) else {
            continue;
        };
        if item.get("success").and_then(Value::as_f64) != Some(1.0) {
            out.insert(id, SteamTagItem::default());
            continue;
        }
        let mut weighted: Vec<(i64, f64)> = list_at(item, "/tags")
            .iter()
            .filter_map(|tag| {
                let weight = tag.get("weight").and_then(Value::as_f64).unwrap_or(0.0);
                Some((id_of(tag.get("tagid"))?, weight))
            })
            .collect();
        weighted.sort_by(|a, b| b.1.total_cmp(&a.1));
        let tag_ids = if weighted.is_empty() {
            list_at(item, "/tagids")
                .iter()
                .filter_map(|id| id_of(Some(id)))
                .collect()
        } else {
            weighted.into_iter().map(|(id, _)| id).collect()
        };
        out.insert(
            id,
            SteamTagItem {
                tag_ids,
                // `original_release_date` for a re-release (a 1997 game sold on Steam since 2015).
                year: year_of_unix(item.pointer("/release/original_release_date"))
                    .or_else(|| year_of_unix(item.pointer("/release/steam_release_date"))),
                controls: Some(controls_of(item)),
                vac: Some(vac_of(item)),
                workshop: Some(workshop_of(item)),
            },
        );
    }
    Ok(out)
}

/// Tag names for tag ids, in order; ids without a name are skipped, duplicates dropped.
pub fn tag_names_of(ids: &[i64], names: &HashMap<i64, String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if let Some(name) = names.get(id) {
            if !name.is_empty() && !out.contains(name) {
                out.push(name.clone());
            }
        }
        if out.len() >= MAX_TAGS {
            break;
        }
    }
    out
}

/// What [`known_steam_app_id`] knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownSteamApp {
    pub app_id: i64,
    /// The id came from a title match rather than the game's store.
    pub matched: bool,
}

/// The Steam app a game's tags come from, without asking Steam: its own (a Steam game, or one the Steam scraper or
/// a size lookup matched), or `None`.
pub fn known_steam_app_id(game: &Game) -> Option<KnownSteamApp> {
    let own = steam_app_id_of(game).or_else(|| {
        let sources = game.metadata.sources.as_ref()?;
        parse_positive_id(sources.get("steam")?)
    });
    if let Some(app_id) = own {
        return Some(KnownSteamApp {
            app_id,
            matched: false,
        });
    }
    let sized = game.metadata.storage.as_ref()?.steam_app_id?;
    (sized > 0).then_some(KnownSteamApp {
        app_id: sized,
        matched: true,
    })
}

fn title_of(game: &Game) -> String {
    game.user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&game.title)
        .to_string()
}

/// Year of a 'YYYY…' release date.
fn year_of(release_date: Option<&str>) -> Option<i32> {
    let year = release_date?.get(..4)?;
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    year.parse().ok()
}

/// Whether a Steam app found by title is this game: the same year within one, as the install sizes require. Steam's
/// original release date counts for a re-release (a GOG copy of a 1997 game, sold on Steam since 2015); a newer game
/// with the same name (Prey 2006 / Prey 2017) is not it. Either year unknown: taken.
pub fn same_release(game_year: Option<i32>, steam_year: Option<i32>) -> bool {
    match (game_year, steam_year) {
        (Some(game), Some(steam)) => (game - steam).abs() <= 1,
        _ => true,
    }
}

fn is_set(text: &Option<String>) -> bool {
    text.as_deref().is_some_and(|text| !text.is_empty())
}

/// Whether a Steam tags record comes from a tags read (or a title search): it names the Steam app, the title searched
/// for, or when it was read / missed. A record without any of them holds only the game page's own Workshop answer
/// (SteamTagsService::check_workshop): the game's tags are still unread.
pub fn steam_tags_read(record: &SteamTagsRecord) -> bool {
    record.app_id.is_some()
        || record.title.is_some()
        || is_set(&record.missed_at)
        || is_set(&record.updated_at)
}

fn date_ms(iso: Option<&str>) -> Option<i64> {
    js_date_parse(iso?).map(|date| date.timestamp_millis())
}

/// Whether a game's tags should be read now.
pub fn steam_tags_due(game: &Game, now: i64) -> bool {
    if never_on_steam(game.source) {
        return false;
    }
    let title = title_of(game);
    if title.is_empty() {
        return false;
    }
    // No record, or only the Workshop answer the game page asked for (check_workshop): not read yet.
    let Some(record) = game
        .metadata
        .steam_tags
        .as_ref()
        .filter(|record| steam_tags_read(record))
    else {
        return true;
    };
    match known_steam_app_id(game) {
        // The game was matched to a Steam app since (a picked metadata match, a size lookup), or to another one.
        Some(known) => {
            if record.app_id != Some(known.app_id) {
                return true;
            }
        }
        None => match &record.title {
            // Read through a Steam app the game no longer has (a metadata match replaced): search by title instead.
            None if record.app_id.is_some() => return true,
            // A title search was made for another title (the user changed the title).
            Some(searched) if *searched != title => return true,
            _ => {}
        },
    }
    let missed = is_set(&record.missed_at);
    // Read before the controls were (0.1.127): once more, for the game page's controls badge. Read before Valve
    // Anti-Cheat was (PeerParty): once more, so PeerParty knows whether the game has VAC.
    if record.app_id.is_some() && !missed && (record.controls.is_none() || record.vac.is_none()) {
        return true;
    }
    if missed {
        return date_ms(record.missed_at.as_deref())
            .is_some_and(|at| now - at >= STEAM_TAGS_MISS_RETRY_MS);
    }
    date_ms(record.updated_at.as_deref()).is_none_or(|at| now - at >= STEAM_TAGS_REFRESH_MS)
}

/// `applyMetadata`'s options, as the Steam tags pass them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SteamTagsApplyOptions {
    pub overwrite: Option<bool>,
    pub quiet: Option<bool>,
}

/// The part of the library the Steam tags use (`SteamTagsDeps.library`).
pub trait SteamTagsLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// Only the metadata fields that are set are written.
    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: SteamTagsApplyOptions);
}

impl SteamTagsLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: SteamTagsApplyOptions) {
        // The result (the game as written) is not used; a game that left the library meanwhile has nothing to write to.
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(metadata),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: options.overwrite,
                quiet: options.quiet,
                ..Default::default()
            },
        );
    }
}

/// `SteamTagsDeps.settings`.
pub trait SteamTagsSettings: Send + Sync {
    fn get(&self) -> Settings;
}

impl SteamTagsSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

pub type FetchTagNames =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<HashMap<i64, String>>> + Send + Sync>;
pub type FetchTagIds = Arc<
    dyn Fn(Vec<i64>) -> BoxFuture<'static, anyhow::Result<HashMap<i64, SteamTagItem>>>
        + Send
        + Sync,
>;
pub type FindAppId =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
pub type SearchWait = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;
/// Milliseconds since the epoch.
pub type NowMs = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type SleepMs = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct SteamTagsDeps {
    pub library: Arc<dyn SteamTagsLibrary>,
    pub settings: Arc<dyn SteamTagsSettings>,
    pub log: Logger,
    /// Tests.
    pub fetch_tag_names: Option<FetchTagNames>,
    pub fetch_tag_ids: Option<FetchTagIds>,
    pub find_app_id: Option<FindAppId>,
    /// Waits before each title search (tests: none).
    pub search_wait: Option<SearchWait>,
    pub now: Option<NowMs>,
    pub sleep: Option<SleepMs>,
}

/// A paired host's games as this PC shows them (streaming service remote_library).
#[async_trait]
pub trait SteamTagsRemote: Send + Sync {
    async fn game(&self, game_id: &str) -> Option<Game>;
    /// remote_workshop's answers changed: the remote library is shown again.
    fn changed(&self);
}

/// Whether a game's Steam answer was read before the Workshop flag was (the game page's Workshop link): it has a Steam
/// app on record and no `workshop`. Read again only when the user refreshes the game's metadata
/// (SteamTagsService::refreshed), never by a background pass.
pub fn workshop_unread(game: &Game) -> bool {
    game.metadata.steam_tags.as_ref().is_some_and(|record| {
        record.app_id.is_some() && !is_set(&record.missed_at) && record.workshop.is_none()
    })
}

struct TagNames {
    at: i64,
    map: Arc<HashMap<i64, String>>,
}

#[derive(Default)]
struct State {
    running: Option<Shared<BoxFuture<'static, ()>>>,
    again: bool,
    disposed: bool,
    names: Option<TagNames>,
    failed_in_row: u32,
    /// Games the user refreshed whose Steam answer predates the Workshop flag (refreshed / workshop_unread).
    refresh_asked: HashSet<String>,
    /// Games whose page asked Steam about their Workshop this run (check_workshop), and the answers for host-only
    /// games.
    workshop_asked: HashSet<String>,
    remote_answers: HashMap<String, bool>,
    remote: Option<Arc<dyn SteamTagsRemote>>,
}

/// A game and the Steam app its tags are read from.
#[derive(Clone)]
struct BatchEntry {
    game_id: String,
    app_id: i64,
    /// The app was found by this title.
    title: Option<String>,
}

struct Inner {
    library: Arc<dyn SteamTagsLibrary>,
    settings: Arc<dyn SteamTagsSettings>,
    log: Logger,
    get_names: FetchTagNames,
    get_ids: FetchTagIds,
    find_app_id: FindAppId,
    search_wait: SearchWait,
    now: NowMs,
    sleep: SleepMs,
    /// The runtime the service was made in: the library's and the settings' changes may be told from a thread
    /// outside any runtime, and the pass must still run in the background.
    made_in: Option<Handle>,
    state: Mutex<State>,
}

impl Inner {
    fn now_iso(&self) -> String {
        DateTime::from_timestamp_millis((self.now)())
            .map(|date| to_iso_string(&date))
            .unwrap_or_default()
    }

    fn is_due(&self, game: &Game) -> bool {
        steam_tags_due(game, (self.now)())
            || (self.state.lock().refresh_asked.contains(&game.id) && workshop_unread(game))
    }

    fn enabled(&self) -> bool {
        self.settings.get().scrapers.steam_tags.enabled && !self.state.lock().disposed
    }

    async fn tag_names(&self) -> anyhow::Result<Arc<HashMap<i64, String>>> {
        let at = (self.now)();
        if let Some(names) = &self.state.lock().names {
            if at - names.at < TAG_LIST_TTL_MS {
                return Ok(names.map.clone());
            }
        }
        let map = Arc::new((self.get_names)().await?);
        self.state.lock().names = Some(TagNames {
            at,
            map: map.clone(),
        });
        Ok(map)
    }

    /// Steam stopped answering: wait, then carry on; false once disabled meanwhile.
    async fn failed(&self, what: &str, err: &anyhow::Error) -> bool {
        self.log
            .debug(format!("{what} failed: {}", describe_error(err)));
        let pause = {
            let mut state = self.state.lock();
            state.failed_in_row += 1;
            let pause = state.failed_in_row >= FAILURES_BEFORE_PAUSE;
            if pause {
                state.failed_in_row = 0;
            }
            pause
        };
        if pause {
            self.log.info(format!(
                "Steam is not answering; tags are read again in {} min",
                PAUSE_AFTER_FAILURES_MS / 60_000
            ));
            (self.sleep)(PAUSE_AFTER_FAILURES_MS).await;
        }
        self.enabled()
    }

    fn answered(&self) {
        self.state.lock().failed_in_row = 0;
    }

    fn write(&self, game_id: &str, record: SteamTagsRecord) {
        self.state.lock().refresh_asked.remove(game_id);
        if self.library.get_game(game_id).is_none() {
            return;
        }
        // Tags change what the game's page shows; a miss does not.
        let quiet = record.tags.is_empty();
        self.library.apply_metadata(
            game_id,
            GameMetadata {
                steam_tags: Some(record),
                ..GameMetadata::default()
            },
            SteamTagsApplyOptions {
                overwrite: Some(true),
                quiet: Some(quiet),
            },
        );
    }

    /// One attempt of read_batch.
    async fn try_batch(&self, batch: &[BatchEntry], tagged: &mut usize) -> anyhow::Result<()> {
        let names = self.tag_names().await?;
        let app_ids: IndexSet<i64> = batch.iter().map(|entry| entry.app_id).collect();
        let items = (self.get_ids)(app_ids.into_iter().collect()).await?;
        self.answered();
        let stamp = self.now_iso();
        for entry in batch {
            // Left out of the answer: asked again next pass.
            let Some(item) = items.get(&entry.app_id) else {
                continue;
            };
            let Some(game) = self.library.get_game(&entry.game_id) else {
                continue;
            };
            if let Some(title) = &entry.title {
                if !same_release(year_of(game.metadata.release_date.as_deref()), item.year) {
                    self.log.debug(format!(
                        "\"{title}\": Steam app {} is from {}, another game",
                        entry.app_id,
                        item.year.unwrap_or_default()
                    ));
                    self.write(
                        &entry.game_id,
                        SteamTagsRecord {
                            title: Some(title.clone()),
                            missed_at: Some(stamp.clone()),
                            ..SteamTagsRecord::default()
                        },
                    );
                    continue;
                }
            }
            let tags = tag_names_of(&item.tag_ids, &names);
            let has_tags = !tags.is_empty();
            self.write(
                &entry.game_id,
                SteamTagsRecord {
                    tags,
                    app_id: Some(entry.app_id),
                    title: entry.title.clone(),
                    updated_at: has_tags.then(|| stamp.clone()),
                    missed_at: (!has_tags).then(|| stamp.clone()),
                    // Always recorded once read (a game Steam says nothing about plays with keyboard and mouse).
                    controls: Some(item.controls.clone().unwrap_or_default()),
                    vac: item.vac,
                    workshop: item.workshop,
                },
            );
            if has_tags {
                *tagged += 1;
            }
        }
        Ok(())
    }

    /// Read and write the tags of a batch. An entry's `title`: the app was found by that title, so its release year
    /// must match the game's (same_release), else the game is recorded as having no Steam app.
    async fn read_batch(&self, batch: &[BatchEntry], tagged: &mut usize) -> bool {
        // Two pauses at most: an answer Steam keeps refusing stops the pass until the next kick.
        for _attempt in 0..FAILURES_BEFORE_PAUSE * 2 {
            match self.try_batch(batch, tagged).await {
                Ok(()) => return true,
                Err(err) => {
                    if !self.failed("Steam tags", &err).await {
                        return false;
                    }
                }
            }
        }
        false
    }

    async fn pass(&self) {
        if !self.enabled() {
            return;
        }
        let due: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|game| self.is_due(game))
            .collect();
        if due.is_empty() {
            return;
        }
        self.log
            .info(format!("reading the Steam tags of {} game(s)", due.len()));
        self.answered();
        // Games with a Steam app first (batched, fast), then those that need a title search (one request each).
        let mut with_app: Vec<BatchEntry> = Vec::new();
        let mut to_search: Vec<&str> = Vec::new();
        for game in &due {
            match known_steam_app_id(game) {
                Some(known) => with_app.push(BatchEntry {
                    game_id: game.id.clone(),
                    app_id: known.app_id,
                    title: None,
                }),
                None => to_search.push(&game.id),
            }
        }
        let mut tagged = 0_usize;
        for batch in with_app.chunks(STEAM_TAGS_BATCH) {
            if !self.enabled() || !self.read_batch(batch, &mut tagged).await {
                return;
            }
        }

        // Other stores' games with no Steam app on record. Like the install sizes: a single Steam copy of the same
        // title in the library decides (two: none); else the Steam game with exactly that title, if its year matches.
        let mut steam_copies: HashMap<String, Vec<i64>> = HashMap::new();
        for game in self.library.games() {
            if game.source != SourceId::Steam {
                continue;
            }
            if let Some(own) = steam_app_id_of(&game) {
                steam_copies
                    .entry(same_game_key(&title_of(&game)))
                    .or_default()
                    .push(own);
            }
        }
        let mut found: Vec<BatchEntry> = Vec::new();
        for game_id in to_search {
            if !self.enabled() {
                return;
            }
            let Some(game) = self
                .library
                .get_game(game_id)
                .filter(|game| self.is_due(game))
            else {
                continue;
            };
            let title = title_of(&game);
            let read_before = game
                .metadata
                .steam_tags
                .as_ref()
                .filter(|record| {
                    record.title.as_deref() == Some(title.as_str()) && is_set(&record.updated_at)
                })
                .and_then(|record| record.app_id);
            let app_id = if let Some(copies) = steam_copies.get(&same_game_key(&title)) {
                match copies.as_slice() {
                    [only] => Some(*only),
                    _ => None,
                }
            } else if read_before.is_some() {
                // Found by this title before (a refresh): read the same app again without searching.
                read_before
            } else {
                (self.search_wait)().await;
                match (self.find_app_id)(title.clone()).await {
                    Ok(app_id) => {
                        self.answered();
                        app_id.filter(|id| *id != 0)
                    }
                    Err(err) => {
                        if !self.failed("Steam search", &err).await {
                            return;
                        }
                        continue;
                    }
                }
            };
            let Some(app_id) = app_id else {
                self.write(
                    game_id,
                    SteamTagsRecord {
                        title: Some(title),
                        missed_at: Some(self.now_iso()),
                        ..SteamTagsRecord::default()
                    },
                );
                continue;
            };
            found.push(BatchEntry {
                game_id: game_id.to_string(),
                app_id,
                title: Some(title),
            });
            if found.len() >= STEAM_TAGS_BATCH {
                if !self.read_batch(&found, &mut tagged).await {
                    return;
                }
                found.clear();
            }
        }
        if !found.is_empty() && !self.read_batch(&found, &mut tagged).await {
            return;
        }
        self.log.info(format!(
            "Steam tags: {tagged} of {} game(s) have tags now",
            due.len()
        ));
    }

    /// Passes until none was asked for during the last one.
    async fn run(self: Arc<Self>) {
        loop {
            self.state.lock().again = false;
            // PORT-NOTE: a pass cannot throw in Rust; a panic in it is logged as the TS logged a thrown error.
            if let Err(panic) = catch_panic_async(self.pass()).await {
                let text = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".to_string());
                self.log.error_with("Steam tags pass failed", text);
            }
            // Decided under one lock, so a kick is never lost between the check and the end of the run.
            let mut state = self.state.lock();
            if !state.again || state.disposed {
                state.running = None;
                return;
            }
        }
    }

    fn kick(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if state.disposed {
            return;
        }
        if state.running.is_some() {
            state.again = true;
            return;
        }
        let work = self.clone().run();
        let runtime = Handle::try_current().ok().or_else(|| self.made_in.clone());
        state.running = Some(match runtime {
            Some(handle) => {
                let task = handle.spawn(work);
                async move {
                    let _ = task.await;
                }
                .boxed()
                .shared()
            }
            // PORT-NOTE: without any tokio runtime the run goes with whoever awaits it (idle).
            None => work.boxed().shared(),
        });
    }
}

/// The Steam user tags in the background (createSteamTags).
#[derive(Clone)]
pub struct SteamTagsService {
    inner: Arc<Inner>,
}

impl SteamTagsService {
    /// Read the tags of every game that is due; a call while a pass runs makes it look again when it ends.
    pub fn kick(&self) {
        self.inner.kick();
    }

    /// Resolves once no pass is running (tests).
    pub async fn idle(&self) {
        loop {
            let running = self.inner.state.lock().running.clone();
            match running {
                Some(running) => running.await,
                None => return,
            }
        }
    }

    /// The user refreshed these games' metadata: one whose Steam answer predates the Workshop flag (workshop_unread)
    /// is read again in the next pass, so its game page learns whether it has a Workshop. Nothing reads it in the
    /// background.
    pub fn refreshed(&self, game_ids: &[String]) {
        if self.inner.state.lock().disposed {
            return;
        }
        let mut any = false;
        for id in game_ids {
            if self
                .inner
                .library
                .get_game(id)
                .is_some_and(|game| workshop_unread(&game))
            {
                self.inner.state.lock().refresh_asked.insert(id.clone());
                any = true;
            }
        }
        if any {
            self.kick();
        }
    }

    /// The game's page opened (api steam_workshop_check): a Steam game whose Workshop answer is not known asks Steam
    /// for that one app, once per game per run, and keeps the answer (metadata.steamTags.workshop; a paired host's
    /// game: in memory, laid over its card by remote_workshop). Resolves with the answer, or `None` when there is none
    /// (not a Steam game, the Steam tags off, asked already, Steam did not answer). Never a background pass; failures
    /// stay quiet.
    pub async fn check_workshop(&self, game_id: &str) -> Option<bool> {
        let inner = &self.inner;
        if !inner.enabled() {
            return None;
        }
        let local = inner.library.get_game(game_id);
        let is_local = local.is_some();
        let game = match local {
            Some(game) => game,
            None => {
                let remote = inner.state.lock().remote.clone();
                remote?.game(game_id).await?
            }
        };
        let known = game
            .metadata
            .steam_tags
            .as_ref()
            .and_then(|record| record.workshop)
            .or_else(|| self.remote_workshop(game_id));
        if known.is_some() {
            return known;
        }
        let app_id = steam_links_app_id(&game)?;
        // Once per game per run, answered or not: opening the page again does not ask again.
        if !inner
            .state
            .lock()
            .workshop_asked
            .insert(game_id.to_string())
        {
            return None;
        }
        let workshop = match (inner.get_ids)(vec![app_id]).await {
            Ok(items) => items.get(&app_id).and_then(|item| item.workshop),
            Err(err) => {
                inner.log.debug(format!(
                    "Steam Workshop of app {app_id}: {}",
                    describe_error(&err)
                ));
                return None;
            }
        };
        if workshop.is_none() {
            inner
                .log
                .debug(format!("Steam Workshop of app {app_id}: Steam did not say"));
        }
        let workshop = workshop?;
        if inner.state.lock().disposed {
            return Some(workshop);
        }
        if !is_local {
            let remote = {
                let mut state = inner.state.lock();
                state.remote_answers.insert(game_id.to_string(), workshop);
                state.remote.clone()
            };
            if let Some(remote) = remote {
                remote.changed();
            }
            return Some(workshop);
        }
        // Gone meanwhile: nothing to write to.
        let Some(current) = inner.library.get_game(game_id) else {
            return Some(workshop);
        };
        let record = current.metadata.steam_tags.unwrap_or_default();
        // The tags pass wrote an answer while this one was on its way.
        if record.workshop.is_some() {
            return Some(workshop);
        }
        // Laid into the game's record (none yet: one holding only this, which steam_tags_due still counts as unread).
        inner.library.apply_metadata(
            game_id,
            GameMetadata {
                steam_tags: Some(SteamTagsRecord {
                    workshop: Some(workshop),
                    ..record
                }),
                ..GameMetadata::default()
            },
            SteamTagsApplyOptions {
                overwrite: Some(true),
                quiet: None,
            },
        );
        Some(workshop)
    }

    /// This PC's own Workshop answer for a paired host's game the host sent none for (`None`: none).
    pub fn remote_workshop(&self, game_id: &str) -> Option<bool> {
        self.inner.state.lock().remote_answers.get(game_id).copied()
    }

    /// The paired hosts' games (streaming service), for check_workshop on a host-only game.
    pub fn use_remote(&self, remote: Arc<dyn SteamTagsRemote>) {
        self.inner.state.lock().remote = Some(remote);
    }

    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
    }
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn create_steam_tags(deps: SteamTagsDeps) -> SteamTagsService {
    SteamTagsService {
        inner: Arc::new(Inner {
            library: deps.library,
            settings: deps.settings,
            log: deps.log,
            get_names: deps
                .fetch_tag_names
                .unwrap_or_else(|| Arc::new(|| fetch_steam_tag_names().boxed())),
            get_ids: deps.fetch_tag_ids.unwrap_or_else(|| {
                Arc::new(|ids: Vec<i64>| async move { fetch_steam_tag_ids(&ids).await }.boxed())
            }),
            find_app_id: deps.find_app_id.unwrap_or_else(|| {
                Arc::new(|title: String| async move { steam_app_id_by_title(&title).await }.boxed())
            }),
            search_wait: deps
                .search_wait
                .unwrap_or_else(|| Arc::new(|| async { SEARCH_LIMITER.take().await }.boxed())),
            now: deps.now.unwrap_or_else(|| Arc::new(system_now_ms)),
            sleep: deps
                .sleep
                .unwrap_or_else(|| Arc::new(|ms| super::http::sleep(ms).boxed())),
            made_in: Handle::try_current().ok(),
            state: Mutex::new(State::default()),
        }),
    }
}
