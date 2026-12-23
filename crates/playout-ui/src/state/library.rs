//! The library store: the full snapshot from the API plus id lookups. The port of state/library.ts.
//!
//! Importing the module subscribed to 'library:changed' and to the progress events of the background passes:
//! [`init`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use futures::channel::oneshot;
use futures::future::{self, FutureExt};
use indexmap::IndexMap;
use playout_shared::types::{
    ArtProgress, ArtProgressStage, EmulatorSetupProgress, Game, HltbProgress, MetadataProgress,
    Platform, PlayOutEvent, PlayOutEventName, PlayersProgress, PlayersProgressStage,
    RatingsProgress, RatingsProgressStage, ScreenshotsProgress,
};

use super::installs::INSTALLS_STORE;
use crate::api::client::api;
use crate::api_ctx;
use crate::lib::change_coalescer::{
    create_change_coalescer, ChangeCoalescer, ChangeCoalescerOptions,
};
use crate::lib::log::{create_log, Log};
use crate::lib::overlay_page::is_overlay_page;
use crate::lib::scan_bars::SizeScan;
use crate::rt;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("library");

// The overlay's page (its window and the in-game offscreen page) has this module too (through shared code), but must
// never hold the library: it keeps only the running game (overlay/running_game.rs). There `refresh` loads nothing and
// 'library:changed' patches nothing, so a scan's full-library event never sends the overlay a second copy.
// `is_overlay_page()` says which page this is.

/// Quiet time after a 'library:changed' before a refresh.
const CHANGE_DEBOUNCE_MS: u64 = 150;
/// The longest an event waits for a refresh.
const CHANGE_MAX_WAIT_MS: u64 = 500;
/// Events naming up to this many games refresh those games one by one instead of the whole snapshot.
const CHANGE_PARTIAL_LIMIT: usize = 50;

/// Library store: the full snapshot from the API plus id lookups. Selectors that derive rows live in
/// lib/library.rs; this store only holds data and refreshes it when the core reports changes.
#[derive(Debug, Clone)]
pub struct LibraryState {
    pub games: Shared<Vec<Game>>,
    pub platforms: Shared<Vec<Platform>>,
    pub by_id: Shared<IndexMap<String, Game>>,
    pub platforms_by_id: Shared<IndexMap<String, Platform>>,
    /// True once the first get_library() resolved (or failed).
    pub loaded: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub generated_at: Option<String>,
    /// The latest 'metadata:progress' payload (the Library header's "fetching covers N left" line); None when idle.
    pub metadata_progress: Option<MetadataProgress>,
    /// Games that moved to another id this run (a converted ROM's record follows its file): old id -> new id.
    pub moved_to: Shared<IndexMap<String, String>>,
    /// Games the install-size pass still has to look up ("sizes N left"); 0 when idle.
    pub sizes_left: i64,
    /// The install-size scan as the bottom bar shows it; total 0 when idle.
    pub size_scan: SizeScan,
    /// The review scores pass as the bottom bar shows it; total 0 when idle.
    pub ratings_scan: RatingsProgress,
    /// The background HowLongToBeat pass as the bottom bar shows it; total 0 when idle.
    pub hltb_scan: HltbProgress,
    /// The background Steam screenshot downloads as the bottom bar shows them; total 0 when idle.
    pub screenshots_scan: ScreenshotsProgress,
    /// Copying the paired hosts' metadata and art into this PC ('host-sync:progress').
    pub host_sync: ScreenshotsProgress,
    /// PlayOut's own emulators being set up ('emulator-setup:progress'); total 0 when idle.
    pub emulator_setup: EmulatorSetupProgress,
    /// LaunchBox's player counts being downloaded or read, as the bottom bar shows it; total 0 when idle.
    pub players_scan: PlayersProgress,
    /// The game art downloads (covers, then the remaining art) as the bottom bar shows them; total 0 when idle.
    pub art_scan: ArtProgress,
}

fn initial_state() -> LibraryState {
    LibraryState {
        games: Shared::default(),
        platforms: Shared::default(),
        by_id: Shared::default(),
        platforms_by_id: Shared::default(),
        loaded: false,
        loading: false,
        error: None,
        generated_at: None,
        metadata_progress: None,
        moved_to: Shared::default(),
        sizes_left: 0,
        size_scan: SizeScan::default(),
        ratings_scan: RatingsProgress {
            done: 0,
            total: 0,
            stage: RatingsProgressStage::Steam,
            paused: None,
            current: None,
        },
        hltb_scan: HltbProgress {
            done: 0,
            total: 0,
            current: None,
            source: None,
        },
        screenshots_scan: ScreenshotsProgress {
            done: 0,
            total: 0,
            current: None,
        },
        host_sync: ScreenshotsProgress {
            done: 0,
            total: 0,
            current: None,
        },
        emulator_setup: EmulatorSetupProgress {
            done: 0,
            total: 0,
            stage: None,
            current: None,
            bytes_done: None,
            bytes_total: None,
            files_done: None,
            files_total: None,
        },
        players_scan: PlayersProgress {
            stage: PlayersProgressStage::Reading,
            done: 0,
            total: 0,
        },
        art_scan: ArtProgress {
            stage: ArtProgressStage::Cover,
            done: 0,
            total: 0,
        },
    }
}

pub static LIBRARY_STORE: StoreApi<LibraryState> = create(initial_state);

/// `useLibraryStore(selector)`.
pub fn use_library_store<S: PartialEq + 'static>(
    selector: impl Fn(&LibraryState) -> S + 'static,
) -> S {
    LIBRARY_STORE.use_select(selector)
}

fn games_by_id(games: &[Game]) -> Shared<IndexMap<String, Game>> {
    Shared::new(games.iter().map(|g| (g.id.clone(), g.clone())).collect())
}

fn platforms_by_id(platforms: &[Platform]) -> Shared<IndexMap<String, Platform>> {
    Shared::new(
        platforms
            .iter()
            .map(|p| (p.id.clone(), p.clone()))
            .collect(),
    )
}

/// The refresh under way, for the callers that wait for it.
type InFlight = future::Shared<oneshot::Receiver<()>>;

static IN_FLIGHT: WindowLocal<RefCell<Option<InFlight>>> = WindowLocal::new(|| RefCell::new(None));
static DIRTY: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

impl StoreApi<LibraryState> {
    /// Reload the snapshot; concurrent calls are coalesced into one extra refresh.
    pub async fn refresh(&'static self) {
        if is_overlay_page() {
            LOG.warn(
                "refresh() in the overlay page ignored: the overlay keeps only the running game",
            );
            return;
        }
        if let Some(running) = IN_FLIGHT.cloned() {
            DIRTY.set(true);
            let _ = running.await;
            return;
        }
        let (done, waits) = oneshot::channel();
        let waits = waits.shared();
        IN_FLIGHT.replace(Some(waits.clone()));
        // Its own task, as the promise was: it goes on when the caller goes away.
        rt::spawn_detached(async move {
            loop {
                DIRTY.set(false);
                self.load_snapshot().await;
                if !DIRTY.get() {
                    break;
                }
            }
            IN_FLIGHT.take();
            let _ = done.send(());
        });
        let _ = waits.await;
    }

    /// One get_library(), into the store.
    async fn load_snapshot(&'static self) {
        self.set_state(|s| s.loading = true);
        match api().get_library().await {
            Ok(snapshot) => {
                let by_id = games_by_id(&snapshot.games);
                let platforms_by_id = platforms_by_id(&snapshot.platforms);
                self.set_state(|s| {
                    s.games = Shared::new(snapshot.games);
                    s.platforms = Shared::new(snapshot.platforms);
                    s.by_id = by_id;
                    s.platforms_by_id = platforms_by_id;
                    s.generated_at = Some(snapshot.generated_at);
                    s.loaded = true;
                    s.loading = false;
                    s.error = None;
                });
                // A finished install leaves the installs map only now, when the snapshot shows the game installed.
                self.prune_done_installs();
            }
            Err(err) => {
                LOG.error(format_args!("getLibrary failed: {err}"));
                let error = err.to_string();
                self.set_state(|s| {
                    s.loaded = true;
                    s.loading = false;
                    s.error = Some(error);
                });
            }
        }
    }

    fn prune_done_installs(&'static self) {
        let state = self.get_state();
        INSTALLS_STORE.prune_done(|id| state.by_id.get(id).map(|game| game.installed));
    }

    /// Replace one game locally (e.g. with the Game returned by update_game) without a full refresh.
    pub fn apply_game(&'static self, game: Game) {
        self.apply_games(vec![game]);
    }

    /// Replace or add several games in one state update.
    pub fn apply_games(&'static self, updated: Vec<Game>) {
        self.apply_games_and_remove(updated, &[]);
    }

    /// Replace or add several games and drop the ids that no longer exist, in one state update.
    ///
    /// PORT-NOTE: `applyGames(games, removedIds)`; without ids to remove it is [`Self::apply_games`].
    pub fn apply_games_and_remove(&'static self, updated: Vec<Game>, removed_ids: &[String]) {
        let state = self.get_state();
        let removed: HashSet<&str> = removed_ids.iter().map(String::as_str).collect();
        // The last one given for an id is the one that counts.
        let newest: HashMap<&str, &Game> = updated.iter().map(|g| (g.id.as_str(), g)).collect();
        let mut games: Vec<Game> = state
            .games
            .iter()
            .filter(|g| !removed.contains(g.id.as_str()))
            .map(|g| (*newest.get(g.id.as_str()).unwrap_or(&g)).clone())
            .collect();
        let known: HashSet<String> = games.iter().map(|g| g.id.clone()).collect();
        games.extend(updated.iter().filter(|g| !known.contains(&g.id)).cloned());
        let by_id = games_by_id(&games);
        self.set_state(|s| {
            s.games = Shared::new(games);
            s.by_id = by_id;
            s.platforms_by_id = platforms_by_id(&s.platforms);
        });
    }

    /// Remove one game locally.
    pub fn remove_game(&'static self, id: &str) {
        self.apply_games_and_remove(Vec::new(), &[id.to_string()]);
    }
}

/// Fetch the games an event named, one by one, and patch them in.
async fn refresh_games(ids: Vec<String>) {
    let client = api();
    match future::try_join_all(ids.iter().map(|id| client.get_game(id))).await {
        Ok(games) => {
            let gone: Vec<String> = ids
                .iter()
                .zip(&games)
                .filter(|(_, game)| game.is_none())
                .map(|(id, _)| id.clone())
                .collect();
            let found: Vec<Game> = games.into_iter().flatten().collect();
            let found_ids: Vec<String> = found.iter().map(|g| g.id.clone()).collect();
            LIBRARY_STORE.apply_games_and_remove(found, &gone);
            // A game back under an id it moved away from (a recompilation's own card made again) is that game again.
            let moved_to = LIBRARY_STORE.get_state().moved_to.clone();
            if found_ids.iter().any(|id| moved_to.contains_key(id)) {
                let moved_to = moved_to.updated(|moved| {
                    for id in &found_ids {
                        moved.shift_remove(id);
                    }
                });
                LIBRARY_STORE.set_state(|s| s.moved_to = moved_to);
            }
            LIBRARY_STORE.prune_done_installs();
        }
        Err(err) => {
            LOG.error(format_args!(
                "getGame after library:changed failed; refreshing: {err}"
            ));
            LIBRARY_STORE.refresh().await;
        }
    }
}

/// The core names the games an event touched; a few of them are fetched one by one (`get_game`) and patched in,
/// instead of refetching the whole snapshot (several MB for a 3,000-game library) for one game's new description. A
/// burst of events refreshes at most every 500 ms, so the first covers of a run show up while the stream is still
/// going.
static CHANGES: WindowLocal<ChangeCoalescer> = WindowLocal::new(|| {
    create_change_coalescer(ChangeCoalescerOptions {
        min_ms: Some(CHANGE_DEBOUNCE_MS),
        max_ms: Some(CHANGE_MAX_WAIT_MS),
        limit: Some(CHANGE_PARTIAL_LIMIT),
        on_all: Rc::new(|| {
            rt::spawn_detached(LIBRARY_STORE.refresh());
        }),
        on_games: Rc::new(|ids| {
            // Before the first snapshot there is nothing to patch; the full load is on its way.
            if !LIBRARY_STORE.with(|s| s.loaded) {
                return;
            }
            rt::spawn_detached(refresh_games(ids));
        }),
        ..Default::default()
    })
});

/// Subscribe `$apply` to one of the core's progress events for as long as the window lives.
macro_rules! follow {
    ($event:ident, |$state:ident, $payload:ident| $apply:expr) => {
        let _ = api_ctx::on(PlayOutEventName::$event, |event| {
            let PlayOutEvent::$event(payload) = event else {
                return;
            };
            let $payload = payload.clone();
            LIBRARY_STORE.set_state(|$state| $apply);
        });
    };
}

/// What importing the module did: the store follows 'library:changed' and the background passes. Runs once per
/// window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }

    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::LibraryChanged, |event| {
        let PlayOutEvent::LibraryChanged(payload) = event else {
            return;
        };
        // Both paths (the full refresh and the per-game fetches) stay off in the overlay.
        if is_overlay_page() {
            return;
        }
        if let Some(moves) = payload.moved_to.as_ref().filter(|moves| !moves.is_empty()) {
            let moved_to = LIBRARY_STORE.get_state().moved_to.updated(|moved| {
                for (from, to) in moves {
                    moved.insert(from.clone(), to.clone());
                }
                // A game moved back to an id it had (converted there and back) lives there again: no move out of it
                // remains.
                for to in moves.values() {
                    moved.shift_remove(to);
                }
            });
            LIBRARY_STORE.set_state(|s| s.moved_to = moved_to);
        }
        CHANGES.handle().note(payload.game_ids.as_deref());
    });

    // The core coalesces these to a few per second; the header reads `cover_lane` / `full_lane` from the latest.
    follow!(InstallSizeProgress, |s, payload| {
        s.sizes_left = payload.remaining;
        s.size_scan = SizeScan {
            done: payload.done,
            total: payload.total,
            paused: payload.paused.unwrap_or(false),
            current: payload.current,
        };
    });
    follow!(PlayersProgress, |s, payload| s.players_scan = payload);
    follow!(ArtProgress, |s, payload| s.art_scan = payload);
    follow!(HltbProgress, |s, payload| s.hltb_scan = payload);
    follow!(HostSyncProgress, |s, payload| s.host_sync = payload);
    follow!(EmulatorSetupProgress, |s, payload| s.emulator_setup =
        payload);
    follow!(ScreenshotsProgress, |s, payload| s.screenshots_scan =
        payload);
    follow!(RatingsProgress, |s, payload| s.ratings_scan = payload);
    follow!(MetadataProgress, |s, payload| {
        s.metadata_progress = (payload.queued != Some(0)).then_some(payload);
    });
}

/// The id a game lives under now: `id`, or where its record moved (a converted ROM follows its new file), followed
/// through any later moves.
fn current_game_id(state: &LibraryState, id: Option<&str>) -> Option<String> {
    let mut current = id?;
    // A move is followed once the game is there under its new id (until the library catches up, the old record is).
    for _ in 0..10 {
        match state.moved_to.get(current) {
            Some(next) if !current.is_empty() && state.by_id.contains_key(next) => current = next,
            _ => break,
        }
    }
    Some(current.to_string())
}

/// Hook: the id a game lives under now (see `current_game_id`).
pub fn use_current_game_id(id: Option<&str>) -> Option<String> {
    let id = id.map(str::to_string);
    use_library_store(move |s| current_game_id(s, id.as_deref()))
}

/// Hook: one game by id (re-renders when that game changes).
pub fn use_game(id: Option<&str>) -> Option<Game> {
    let id = id.map(str::to_string);
    use_library_store(move |s| id.as_ref().and_then(|id| s.by_id.get(id)).cloned())
}

/// Hook: the platform row for an id (`None` while unknown).
pub fn use_platform(id: Option<&str>) -> Option<Platform> {
    let id = id.map(str::to_string);
    use_library_store(move |s| {
        id.as_ref()
            .and_then(|id| s.platforms_by_id.get(id))
            .cloned()
    })
}
