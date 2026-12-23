use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::ApiError;
use playout_shared::types::{GameDetails, PlayOutEvent, PlayOutEventName};
use serde_json::json;

use super::use_game_details::{
    use_game_details_with, GameDetailsApi, GameDetailsState, GAME_DETAILS_WAIT_MS,
};
use crate::store::{create, StoreApi};
use crate::testing::{advance, settle, ui_test_with_root};
use crate::window_local::WindowLocal;

/// What a mocked `getGameDetails` call does.
#[derive(Clone)]
enum Answer {
    Details(GameDetails),
    Fails,
    Never,
}

type Listener = Rc<dyn Fn(&PlayOutEvent)>;

/// The mocked `api` of the original test.
#[derive(Default)]
struct MockApi {
    /// The ids `getGameDetails` was called with.
    calls: Vec<String>,
    /// `mockResolvedValueOnce` / `mockRejectedValueOnce`.
    once: VecDeque<Answer>,
    /// `mockResolvedValue` / `mockReturnValue`; None: null.
    answer: Option<Answer>,
    listeners: Vec<(u64, PlayOutEventName, Listener)>,
    next_listener: u64,
}

static MOCK: WindowLocal<RefCell<MockApi>> = WindowLocal::new(|| RefCell::new(MockApi::default()));

const API: GameDetailsApi = GameDetailsApi {
    get_game_details: |id| {
        let answer = MOCK.with_mut(|mock| {
            mock.calls.push(id);
            mock.once.pop_front().or_else(|| mock.answer.clone())
        });
        Box::pin(async move {
            match answer {
                Some(Answer::Details(details)) => Ok(Some(details)),
                Some(Answer::Fails) => Err(ApiError::new("gone")),
                Some(Answer::Never) => std::future::pending().await,
                None => Ok(None),
            }
        })
    },
    on: |event, listener| {
        let id = MOCK.with_mut(|mock| {
            mock.next_listener += 1;
            mock.listeners
                .push((mock.next_listener, event, Rc::from(listener)));
            mock.next_listener
        });
        Box::new(move || MOCK.with_mut(|mock| mock.listeners.retain(|(other, _, _)| *other != id)))
    },
};

fn resolves_with(answer: Answer) {
    MOCK.with_mut(|mock| mock.answer = Some(answer));
}

fn answers_once(answer: Answer) {
    MOCK.with_mut(|mock| mock.once.push_back(answer));
}

fn calls() -> Vec<String> {
    MOCK.with_ref(|mock| mock.calls.clone())
}

fn emit(event: PlayOutEventName, payload: serde_json::Value) {
    let event = PlayOutEvent::from_payload_json(event, payload).expect("a valid payload");
    let listeners: Vec<Listener> = MOCK.with_ref(|mock| {
        mock.listeners
            .iter()
            .filter(|(_, name, _)| *name == event.name())
            .map(|(_, _, listener)| listener.clone())
            .collect()
    });
    for listener in listeners {
        listener(&event);
    }
}

fn details(description: &str) -> GameDetails {
    GameDetails {
        description: Some(description.to_string()),
        short_description: None,
        steam_screenshots: None,
    }
}

/// The rendered `<Probe id={..} />`; None: nothing rendered yet.
static RENDERED: StoreApi<Option<String>> = create(|| None);

/// Every state the hook returned since the last [`render`].
static STATES: WindowLocal<RefCell<Vec<GameDetailsState>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));

#[component]
fn Probe(id: String) -> Element {
    let state = use_game_details_with(Some(&id), API);
    STATES.with_mut(|states| states.push(state));
    rsx! {}
}

#[allow(non_snake_case)]
fn Root() -> Element {
    let id = RENDERED.use_select(|id| id.clone());
    rsx! {
        if let Some(id) = id {
            Probe { id }
        }
    }
}

async fn render(id: &str) {
    STATES.set(Vec::new());
    RENDERED.replace_state(Some(id.to_string()));
    settle().await;
}

fn first_state() -> GameDetailsState {
    STATES
        .with_ref(|states| states.first().cloned())
        .expect("rendered")
}

fn state() -> GameDetailsState {
    STATES
        .with_ref(|states| states.last().cloned())
        .expect("rendered")
}

// describe('useGameDetails')

#[test]
fn asks_for_the_games_details_and_is_loaded_once_they_are_in() {
    ui_test_with_root(Root, async {
        resolves_with(Answer::Details(details("First")));
        render("steam:1").await;
        assert_eq!(
            first_state(),
            GameDetailsState {
                details: None,
                loaded: false
            }
        );
        assert_eq!(calls(), ["steam:1"]);
        assert_eq!(
            state(),
            GameDetailsState {
                details: Some(details("First")),
                loaded: true
            }
        );
    });
}

#[test]
fn asks_again_when_library_changed_names_the_game_or_none_not_for_another_game() {
    ui_test_with_root(Root, async {
        resolves_with(Answer::Details(details("First")));
        render("steam:1").await;
        resolves_with(Answer::Details(details("Scraped")));
        emit(
            PlayOutEventName::LibraryChanged,
            json!({ "reason": "metadata", "gameIds": ["steam:2"] }),
        );
        settle().await;
        assert_eq!(calls().len(), 1);
        emit(
            PlayOutEventName::LibraryChanged,
            json!({ "reason": "metadata", "gameIds": ["steam:1"] }),
        );
        settle().await;
        assert_eq!(state().details, Some(details("Scraped")));
        emit(
            PlayOutEventName::LibraryChanged,
            json!({ "reason": "scan" }),
        );
        settle().await;
        assert_eq!(calls().len(), 3);
    });
}

#[test]
fn follows_streaming_library_for_a_paired_hosts_game_only() {
    // The listener does not read the payload; the original sent `{}`.
    let remote_library = || json!({ "games": [], "alsoOnHost": {}, "updatedAt": "" });
    ui_test_with_root(Root, async move {
        resolves_with(Answer::Details(GameDetails {
            description: None,
            short_description: None,
            steam_screenshots: None,
        }));
        render("steam:1").await;
        emit(PlayOutEventName::StreamingLibrary, remote_library());
        settle().await;
        assert_eq!(calls().len(), 1);
        render("remote:h1:steam:2").await;
        emit(PlayOutEventName::StreamingLibrary, remote_library());
        settle().await;
        assert_eq!(
            calls().last().map(String::as_str),
            Some("remote:h1:steam:2")
        );
        assert_eq!(calls().len(), 3);
    });
}

#[test]
fn never_shows_another_games_details_and_stops_waiting_after_a_moment() {
    ui_test_with_root(Root, async {
        answers_once(Answer::Details(details("One")));
        render("steam:1").await;
        resolves_with(Answer::Never);
        render("steam:2").await;
        assert_eq!(
            first_state(),
            GameDetailsState {
                details: None,
                loaded: false
            }
        );
        assert_eq!(
            state(),
            GameDetailsState {
                details: None,
                loaded: false
            }
        );
        advance(GAME_DETAILS_WAIT_MS).await;
        assert_eq!(
            state(),
            GameDetailsState {
                details: None,
                loaded: true
            }
        );
    });
}

#[test]
fn keeps_what_it_showed_when_asking_again_fails() {
    ui_test_with_root(Root, async {
        answers_once(Answer::Details(details("Kept")));
        render("steam:1").await;
        answers_once(Answer::Fails);
        emit(
            PlayOutEventName::LibraryChanged,
            json!({ "reason": "metadata", "gameIds": ["steam:1"] }),
        );
        settle().await;
        assert_eq!(calls().len(), 2);
        assert_eq!(state().details, Some(details("Kept")));
    });
}
