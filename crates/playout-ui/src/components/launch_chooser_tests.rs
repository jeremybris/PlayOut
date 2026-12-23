//! The port of LaunchChooser.test.tsx.
//!
//! The launch chooser (Play on a game with more than one way to start): a row per play choice, A starts the focused
//! one, B closes without starting, Y starts it and remembers it; the remembered one is focused first. press_play opens
//! it only when the game asks.

mod api;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::api::LaunchGameOptions;
use playout_shared::types::Game;
use serde_json::{json, Value};

use self::api::SpyApi;
use super::console_icon_tests::page::{page_test, El, Page};
use super::launch_chooser::LaunchChooser;
use crate::api_ctx::provide_api;
use crate::input::actions::{dispatch_action, Action, ActionSource};
use crate::input::focus::{get_current_focus_key, init_focus};
use crate::state::launch::{press_play, LaunchChoice};
use crate::state::library::LIBRARY_STORE;
use crate::state::ui::{Modal, UI_STORE};

const DIR: &str = "C:\\GOG\\Fallout New Vegas";
const GAME_ID: &str = "gog:1454587428";
const GAME_ONLY: &str = "gog:aaaaaaaaaa";

fn launch_options() -> Value {
    let spec =
        json!({ "kind": "exec", "file": format!("{DIR}\\FalloutNV.exe"), "args": [], "cwd": DIR });
    json!([
        {
            "id": GAME_ONLY,
            "name": "Fallout: New Vegas (game only)",
            "spec": spec,
            "isPlay": true,
            "source": "store"
        },
        { "id": "gog:bbbbbbbbbb", "name": "G.E.C.K.", "spec": spec, "isPlay": false, "source": "store" }
    ])
}

/// `user: { launch: { defaultId, alwaysAsk } }`.
fn remembered(option_id: &str, always_ask: bool) -> Value {
    let mut launch = json!({ "defaultId": option_id });
    if always_ask {
        launch["alwaysAsk"] = json!(true);
    }
    json!({ "launch": launch })
}

fn game_with(user: Option<Value>, options: Value) -> Game {
    serde_json::from_value(json!({
        "id": GAME_ID,
        "source": "gog",
        "externalId": "1454587428",
        "platformId": "gog",
        "title": "Fallout: New Vegas",
        "sortTitle": "fallout: new vegas",
        "installed": true,
        "installDir": DIR,
        "launch": { "kind": "exec", "file": format!("{DIR}\\FalloutNVLauncher.exe"), "args": [], "cwd": DIR },
        "tracking": { "mode": "installDir", "installDir": DIR },
        "launchOptions": options,
        "launchName": "Fallout: New Vegas",
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": user.unwrap_or_else(|| json!({}))
    }))
    .expect("a game")
}

fn make_game(user: Option<Value>) -> Game {
    game_with(user, launch_options())
}

fn option_choice(id: &str) -> Option<LaunchGameOptions> {
    Some(LaunchGameOptions {
        launch_option_id: Some(id.to_string()),
        ..Default::default()
    })
}

/// The chooser open on a game, in a window with the recording API.
struct Opened {
    page: Page,
    api: Arc<SpyApi>,
    closed: Rc<Cell<u32>>,
}

async fn open(game: Game) -> Opened {
    let api = Arc::new(SpyApi::default());
    let closed = Rc::new(Cell::new(0));
    let mut page = Page::new({
        let closed = closed.clone();
        move || {
            let closed = closed.clone();
            rsx! {
                LaunchChooser { game_id: GAME_ID, on_close: move |_: ()| closed.set(closed.get() + 1) }
            }
        }
    });
    page.run(|| {
        provide_api(api.clone());
        init_focus();
        LIBRARY_STORE.apply_games(vec![game]);
    });
    page.render();
    page.settle().await;
    Opened { page, api, closed }
}

impl Opened {
    async fn press(&mut self, action: Action) {
        self.page.run(|| {
            dispatch_action(action, ActionSource::Gamepad);
        });
        self.page.settle().await;
    }

    fn rows(&self) -> Vec<El> {
        self.page
            .host()
            .class("modal")
            .expect("the dialog")
            .all(&|el| el.attr("role") == Some("menuitem"))
    }

    /// The focused option: what follows `launchchooser-<n>:opt:` in the focus key.
    fn focused_option(&self) -> String {
        let key = self.page.run(get_current_focus_key).expect("a focus key");
        let rest = key
            .strip_prefix("launchchooser-")
            .expect("the chooser's key");
        let (opening, option) = rest.split_once(":opt:").expect("an option's key");
        assert!(opening.parse::<u32>().is_ok(), "{key}");
        option.to_string()
    }
}

#[test]
fn lists_the_play_choices_no_tools_and_focuses_the_first_a_starts_the_focused_one() {
    page_test(async {
        let mut chooser = open(make_game(None)).await;
        let labels: Vec<String> = chooser
            .rows()
            .iter()
            .filter_map(|row| row.class("u-grow"))
            .map(|label| label.text())
            .collect();
        assert_eq!(
            labels,
            ["Fallout: New Vegas", "Fallout: New Vegas (game only)"]
        );
        assert_eq!(chooser.focused_option(), "default");
        chooser.press(Action::Down).await;
        chooser.press(Action::Accept).await;
        assert_eq!(chooser.closed.get(), 1);
        assert_eq!(
            *chooser.api.launches.lock(),
            [(GAME_ID.to_string(), option_choice(GAME_ONLY))]
        );
        assert!(chooser.api.defaults.lock().is_empty());
    });
}

#[test]
fn b_closes_without_starting_anything() {
    page_test(async {
        let mut chooser = open(make_game(None)).await;
        chooser.press(Action::Back).await;
        assert_eq!(chooser.closed.get(), 1);
        assert!(chooser.api.launches.lock().is_empty());
    });
}

#[test]
fn y_remembers_the_focused_option_then_starts_it() {
    page_test(async {
        let mut chooser = open(make_game(None)).await;
        chooser.press(Action::Down).await;
        chooser.press(Action::Y).await;
        assert_eq!(
            *chooser.api.defaults.lock(),
            [(GAME_ID.to_string(), Some(GAME_ONLY.to_string()))]
        );
        assert_eq!(
            *chooser.api.launches.lock(),
            [(GAME_ID.to_string(), option_choice(GAME_ONLY))]
        );
        assert_eq!(chooser.closed.get(), 1);
    });
}

#[test]
fn focuses_the_remembered_option_first_when_the_game_asks_every_time_anyway() {
    page_test(async {
        let chooser = open(make_game(Some(remembered(GAME_ONLY, true)))).await;
        assert_eq!(chooser.focused_option(), GAME_ONLY);
        assert!(chooser.rows()[1].text().contains("Default"));
    });
}

// --- press_play -----------------------------------------------------------------------------------------------------

/// PORT-NOTE: the original replaced the store's `openModal` with a spy; here the store's open modals are looked at.
#[test]
fn press_play_opens_the_chooser_when_the_game_asks_and_starts_at_once_otherwise() {
    page_test(async {
        let api = Arc::new(SpyApi::default());
        let mut page = Page::new(|| rsx! {});
        page.run(|| provide_api(api.clone()));
        page.render();
        let choosers = |page: &Page| {
            page.run(|| {
                let modals = UI_STORE.get_state().modals.clone();
                assert!(modals.iter().all(|entry| {
                    matches!(&entry.modal, Modal::LaunchChooser { game_id } if game_id == GAME_ID)
                }));
                modals.len()
            })
        };

        page.run(|| press_play(&make_game(None), None));
        page.settle().await;
        assert_eq!(choosers(&page), 1);
        assert!(api.launches.lock().is_empty());

        page.run(|| press_play(&make_game(Some(remembered(GAME_ONLY, false))), None));
        page.settle().await;
        assert_eq!(
            api.launches.lock().last(),
            Some(&(GAME_ID.to_string(), None))
        );

        let choice = LaunchChoice {
            launch_option_id: Some("default".to_string()),
            ..Default::default()
        };
        page.run(|| press_play(&make_game(None), Some(choice)));
        page.settle().await;
        assert_eq!(
            api.launches.lock().last(),
            Some(&(GAME_ID.to_string(), option_choice("default")))
        );

        // Only a tool besides the game itself: nothing to choose.
        let mut options = launch_options();
        options.as_array_mut().expect("the options").remove(0);
        page.run(|| press_play(&game_with(None, options), None));
        page.settle().await;
        assert_eq!(choosers(&page), 1);
        assert_eq!(api.launches.lock().len(), 3);
    });
}
