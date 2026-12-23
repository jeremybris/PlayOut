//! The game page's long fields: the port of hooks/useGameDetails.ts.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use futures::future::LocalBoxFuture;
use playout_shared::api::ApiResult;
use playout_shared::types::{GameDetails, PlayOutEvent, PlayOutEventName};

use crate::api::client::api;
use crate::react::*;
use crate::{api_ctx, rt};

/// The longest the game page waits for the first answer before it shows its text block anyway (`loaded` of
/// [`use_game_details`]).
pub const GAME_DETAILS_WAIT_MS: u64 = 400;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GameDetailsState {
    /// The game's description, short description and Steam store screenshots as shown; None before (or without) them.
    pub details: Option<GameDetails>,
    /// The first answer for this game is in (or took longer than GAME_DETAILS_WAIT_MS, or failed).
    pub loaded: bool,
}

/// The part of the API the hook uses, so a test can put its own in (what the test's mocked `api` was).
#[derive(Clone, Copy)]
pub(super) struct GameDetailsApi {
    pub get_game_details: fn(String) -> LocalBoxFuture<'static, ApiResult<Option<GameDetails>>>,
    pub on: fn(PlayOutEventName, Box<dyn Fn(&PlayOutEvent)>) -> Unsubscribe,
}

const WINDOW_API: GameDetailsApi = GameDetailsApi {
    get_game_details: |id| Box::pin(async move { api().get_game_details(&id).await }),
    on: |event, listener| api_ctx::on(event, listener),
};

#[derive(Clone, PartialEq)]
struct Answer {
    id: String,
    details: Option<GameDetails>,
}

/// The game page's long fields (shared library_game): the library the screens keep leaves them out, so the page asks
/// the core for them (api.get_game_details) when it opens on a game, and again whenever the core says that game changed
/// ('library:changed' naming it, or naming none: a scan; a paired host's game: 'streaming:library'), so a first scrape,
/// a Refresh metadata, a rematch or an Edit sheet save shows its new text while the page stays open. The last answer
/// stays shown while a new one is asked for (no flicker); another game starts empty.
pub fn use_game_details(game_id: Option<&str>) -> GameDetailsState {
    use_game_details_with(game_id, WINDOW_API)
}

/// [`use_game_details`] on a given API.
pub(super) fn use_game_details_with(
    game_id: Option<&str>,
    api: GameDetailsApi,
) -> GameDetailsState {
    // An empty id is no game, as in the original.
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    let mut answer = use_signal(|| None::<Answer>);
    let mut waited_for = use_signal(|| None::<String>);

    use_effect_with(game_id.clone(), move |game_id| {
        let Some(game_id) = game_id.clone() else {
            return no_cleanup();
        };
        let live = Rc::new(Cell::new(true));
        // Only the latest request may answer: an older one finishing late must not put back older text.
        let asked = Rc::new(Cell::new(0_u64));
        let load: Rc<dyn Fn()> = {
            let game_id = game_id.clone();
            let live = live.clone();
            Rc::new(move || {
                let mine = asked.get() + 1;
                asked.set(mine);
                let game_id = game_id.clone();
                let live = live.clone();
                let asked = asked.clone();
                let request = (api.get_game_details)(game_id.clone());
                rt::spawn_detached(async move {
                    let result = request.await;
                    let current = live.get() && mine == asked.get();
                    match result {
                        Ok(details) => {
                            if current {
                                let next = Answer {
                                    id: game_id,
                                    details,
                                };
                                set_if_changed(&mut answer, Some(next));
                            }
                        }
                        Err(err) => {
                            tracing::warn!("[playout:game-details] getGameDetails failed: {err}");
                            // Keep what this game showed; a first ask that failed shows the page without them.
                            if current && !answered_for(answer, &game_id) {
                                let next = Answer {
                                    id: game_id,
                                    details: None,
                                };
                                answer.set(Some(next));
                            }
                        }
                    }
                });
            })
        };
        load();
        let timer = {
            let game_id = game_id.clone();
            rt::set_timeout(GAME_DETAILS_WAIT_MS, move || {
                set_if_changed(&mut waited_for, Some(game_id));
            })
        };
        let off_library = {
            let load = load.clone();
            let game_id = game_id.clone();
            (api.on)(
                PlayOutEventName::LibraryChanged,
                Box::new(move |event| {
                    let PlayOutEvent::LibraryChanged(payload) = event else {
                        return;
                    };
                    if payload
                        .game_ids
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&game_id))
                    {
                        load();
                    }
                }),
            )
        };
        let off_remote = if game_id.starts_with("remote:") {
            (api.on)(
                PlayOutEventName::StreamingLibrary,
                Box::new(move |_event| load()),
            )
        } else {
            noop_unsubscribe()
        };
        cleanup(move || {
            live.set(false);
            rt::clear_timeout(timer);
            off_library();
            off_remote();
        })
    });

    let answer = answer();
    let waited_for = waited_for();
    let mine = answer.filter(|answer| Some(&answer.id) == game_id.as_ref());
    GameDetailsState {
        loaded: game_id.is_none() || mine.is_some() || waited_for == game_id,
        details: mine.and_then(|answer| answer.details),
    }
}

fn answered_for(answer: Signal<Option<Answer>>, game_id: &str) -> bool {
    answer
        .peek()
        .as_ref()
        .is_some_and(|answer| answer.id == game_id)
}
