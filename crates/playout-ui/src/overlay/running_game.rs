//! The overlay's one game: the port of overlay/runningGame.ts.
//!
//! The running PlayOut game (use_running_game_id), fetched alone with api.get_game. The overlay never loads the library
//! (state/library.rs stays empty in the overlay's page): every overlay reader (the header's "over" line, Quit game's
//! title, the per-game power profile, the game's playlist) needs only this game, so a second copy of the whole library
//! never sits in the overlay's window or the in-game offscreen page. It is a store of its own, not a one-game mode of
//! the library store, so shared code never sees a one-game library.
//!
//! A screen that lists games in the overlay (recent games, a game switcher) would need its own fetch.
//!
//! Importing the module subscribed to 'library:changed': [`init`].

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};

use super::shared::use_running_game_id;
use crate::api::client::api;
use crate::api_ctx;
use crate::lib::change_coalescer::{create_change_coalescer, ChangeCoalescerOptions};
use crate::lib::log::{create_log, Log};
use crate::react::use_effect_with;
use crate::rt;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("overlay-game");

/// Quiet time after a 'library:changed' naming the running game before it is asked for again, and the longest wait.
const CHANGE_DEBOUNCE_MS: u64 = 150;
const CHANGE_MAX_WAIT_MS: u64 = 500;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunningGameState {
    /// The game the overlay is over (None: none).
    pub game_id: Option<String>,
    /// That game as main last sent it; None while asked for, when PlayOut does not know it, or with no game.
    pub game: Option<Game>,
}

/// Only the latest request may answer: an older one finishing late must not put back an older game (or another one).
static ASKED: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

/// `useRunningGameStore`.
pub static RUNNING_GAME_STORE: StoreApi<RunningGameState> = create(RunningGameState::default);

/// `useRunningGameStore(selector)`.
pub fn use_running_game_store<S: PartialEq + 'static>(
    selector: impl Fn(&RunningGameState) -> S + 'static,
) -> S {
    RUNNING_GAME_STORE.use_select(selector)
}

impl StoreApi<RunningGameState> {
    /// Follow another running game (or none): the old one is dropped and the new one asked for.
    pub fn set_game_id(&'static self, id: Option<&str>) {
        if self.with(|s| s.game_id.as_deref() == id) {
            return;
        }
        self.set_state(|s| {
            s.game_id = id.map(str::to_string);
            s.game = None;
        });
        rt::spawn_detached(self.reload());
    }

    /// Ask main for the running game again (a 'library:changed' naming it, or the overlay opening).
    ///
    /// Not an `async fn`: the request counts as the latest one from the moment it is made, as in the original, not
    /// from when it is first awaited.
    pub fn reload(&'static self) -> impl Future<Output = ()> + 'static {
        let id = self.with(|s| s.game_id.clone());
        let mine = ASKED.get() + 1;
        ASKED.set(mine);
        async move {
            let Some(id) = id.filter(|id| !id.is_empty()) else {
                return;
            };
            match api().get_game(&id).await {
                Ok(game) => {
                    let current = self.with(|s| s.game_id.as_deref() == Some(id.as_str()));
                    if mine == ASKED.get() && current {
                        self.set_state(|s| s.game = game);
                    }
                }
                // Keep what was shown; the next change or open asks again.
                Err(err) => LOG.warn(format_args!("getGame({id}) failed: {err}")),
            }
        }
    }

    /// Replace the game locally (e.g. with the Game returned by api.update_game), if it is the running one.
    pub fn apply_game(&'static self, game: Game) {
        if self.with(|s| s.game_id.as_deref() == Some(game.id.as_str())) {
            self.set_state(|s| s.game = Some(game));
        }
    }
}

/// What importing this module did in the renderer. Called once per window by `entry`.
///
/// 'library:changed' asks for the running game again only when it names that game, or names none (a scan: anything
/// may have changed). A burst of events (the art pipeline sends one every 250 ms) becomes one get_game.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    let changes = create_change_coalescer(ChangeCoalescerOptions {
        min_ms: Some(CHANGE_DEBOUNCE_MS),
        max_ms: Some(CHANGE_MAX_WAIT_MS),
        on_all: Rc::new(|| {
            rt::spawn_detached(RUNNING_GAME_STORE.reload());
        }),
        on_games: Rc::new(|ids| {
            let game_id = RUNNING_GAME_STORE.with(|s| s.game_id.clone());
            if game_id.is_some_and(|id| !id.is_empty() && ids.contains(&id)) {
                rt::spawn_detached(RUNNING_GAME_STORE.reload());
            }
        }),
        ..Default::default()
    });
    let _ = api_ctx::on(PlayOutEventName::LibraryChanged, move |event| {
        let PlayOutEvent::LibraryChanged(payload) = event else {
            return;
        };
        let game_id = RUNNING_GAME_STORE.with(|s| s.game_id.clone());
        let Some(game_id) = game_id.filter(|id| !id.is_empty()) else {
            return;
        };
        // Ids that are not the running game's change nothing here; they are not even kept for the coalescer.
        match &payload.game_ids {
            None => changes.note(None),
            Some(ids) if ids.contains(&game_id) => changes.note(Some(&[game_id])),
            Some(_) => {}
        }
    });
}

/// OverlayApp, once: keep the store on the running game (the performance status's, the overlay's or the session's).
pub fn use_running_game_sync() {
    let game_id = use_running_game_id();
    use_effect_with(game_id, |game_id| {
        RUNNING_GAME_STORE.set_game_id(game_id.as_deref());
    });
}

/// Hook: the running PlayOut game, when there is one and main has sent it. Only the game use_running_game_id names: in
/// the render before use_running_game_sync follows a new game, the old one is not shown under it.
pub fn use_running_game() -> Option<Game> {
    let game_id = use_running_game_id();
    use_running_game_store(move |s| {
        s.game
            .as_ref()
            .filter(|game| Some(&game.id) == game_id.as_ref())
            .cloned()
    })
}
