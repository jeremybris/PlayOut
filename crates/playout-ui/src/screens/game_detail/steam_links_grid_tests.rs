//! The port of SteamLinksGrid.test.tsx.
//!
//! The Steam links grid right of the feature grid: Store, Workshop, PCGamingWiki and Guides in that order, Steam games
//! only, an empty Workshop square unless Steam said the game has one (not known: the page asks main), and the in-app
//! web viewer a square opens.
//!
//! The window here has no layout, so the page's place (`set_web_viewer_bounds`) is never measured: see
//! notes/not-ported/ui_screens_game_detail_4.md.

mod api;
#[allow(dead_code)]
#[path = "../../components/console_icon_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::types::{Game, PlayOutEvent};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerHeld, WebViewerState};
use serde_json::{json, Value};

use self::api::SpyApi;
use self::page::{page_test, El, Node, Page};
use super::steam_links::{present_steam_links, steam_links_of, STEAM_LINK_FOCUS};
use super::steam_links_grid::SteamLinksGrid;
use crate::api_ctx::provide_api;
use crate::input::actions::{dispatch_action, pop_layer, push_layer, Action, ActionSource};
use crate::input::focus::{get_current_focus_key, init_focus, set_focus};
use crate::store::{create, StoreApi};

/// `steamGame(over)`: Portal 2, with the fields of `over` in place of its own.
fn steam_game(over: Value) -> Game {
    let mut game = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        // Steam said the app has a Workshop: all four squares.
        "metadata": { "steamTags": { "tags": [], "workshop": true } },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(game), Value::Object(over)) = (game.as_object_mut(), over) {
        game.extend(over);
    }
    serde_json::from_value(game).expect("a game")
}

fn no_workshop() -> Value {
    json!({ "metadata": { "steamTags": { "tags": [], "workshop": false } } })
}

/// The game the window's grid shows.
static SHOWN: StoreApi<Option<Game>> = create(|| None);

/// A window with the grid of one game in it, on the recording API.
struct Opened {
    page: Page,
    api: Arc<SpyApi>,
}

impl Opened {
    fn new() -> Self {
        let api = Arc::new(SpyApi::default());
        let mut page = Page::new(|| {
            let game = SHOWN.use_select(Clone::clone);
            rsx! {
                if let Some(game) = game {
                    SteamLinksGrid { game }
                }
            }
        });
        page.run(|| {
            provide_api(api.clone());
            init_focus();
        });
        page.render();
        Self { page, api }
    }

    /// `render(game)`, then `flush()`.
    async fn render(&mut self, game: Game) {
        self.page
            .run(|| SHOWN.set_state(|shown| *shown = Some(game)));
        self.page.settle().await;
    }

    async fn with(game: Game) -> Self {
        let mut opened = Self::new();
        opened.render(game).await;
        opened
    }

    fn grid(&self) -> El {
        self.page
            .host()
            .class("gdetail__steam-links")
            .expect("the grid")
    }

    /// `document.querySelector('.class')`.
    fn class(&self, class: &str) -> Option<El> {
        self.page.host().class(class)
    }

    /// Click a link's square.
    async fn open(&mut self, kind: &str) {
        let square = self.class(&format!("gdetail__steam-link--{kind}"));
        self.page.click(square).await;
    }

    async fn press(&mut self, action: Action) {
        self.page.run(|| {
            dispatch_action(action, ActionSource::Gamepad);
        });
        self.page.settle().await;
    }

    /// `emit('web-viewer:state', state)`.
    async fn emit(&mut self, state: WebViewerState) {
        self.page
            .run(|| self.api.emit(PlayOutEvent::WebViewerState(state)));
        self.page.settle().await;
    }

    fn workshop_checks(&self) -> Vec<String> {
        self.api.workshop_checks.lock().clone()
    }
}

fn cells(grid: &El) -> Vec<String> {
    grid.children
        .iter()
        .filter_map(|child| match child {
            Node::El(el) => Some(el),
            Node::Text(_) => None,
        })
        .map(|el| {
            if el.has_class("gdetail__features-empty") {
                return "empty".to_string();
            }
            let class = el.attr("class").unwrap_or_default();
            class
                .split_whitespace()
                .find_map(|name| name.strip_prefix("gdetail__steam-link--"))
                .unwrap_or(class)
                .to_string()
        })
        .collect()
}

fn buttons(el: &El) -> Vec<El> {
    el.all(&|el| el.tag == "button")
}

fn filled(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

// --- steam_links_of -------------------------------------------------------------------------------------------------

#[test]
fn is_for_steam_games_only_workshop_only_when_steam_says_there_is_one() {
    use SteamLinkKind::{Guides, Pcgamingwiki, Store, Workshop};
    let links = steam_links_of(&steam_game(json!({}))).expect("the links");
    assert_eq!(links.app_id, 620);
    assert_eq!(links.kinds, [Store, Workshop, Pcgamingwiki, Guides]);
    let kinds = |over: Value| steam_links_of(&steam_game(over)).map(|links| links.kinds);
    assert_eq!(
        kinds(no_workshop()),
        Some(vec![Store, Pcgamingwiki, Guides])
    );
    // Not known yet: left out too.
    assert_eq!(
        kinds(json!({ "metadata": {} })),
        Some(vec![Store, Pcgamingwiki, Guides])
    );
    assert_eq!(
        present_steam_links(&steam_game(
            json!({ "metadata": { "steamTags": { "tags": ["Action"] } } })
        )),
        "store|pcgamingwiki|guides"
    );
    assert_eq!(
        steam_links_of(&steam_game(
            json!({ "source": "gog", "extra": { "steamAppId": 620 } })
        )),
        None
    );
    assert_eq!(
        present_steam_links(&steam_game(
            json!({ "source": "rom", "externalId": "x.sfc" })
        )),
        ""
    );
}

// --- SteamLinksGrid -------------------------------------------------------------------------------------------------

#[test]
fn shows_store_workshop_pcgamingwiki_and_guides_in_that_order_with_names() {
    page_test(async {
        let opened = Opened::with(steam_game(json!({}))).await;
        let grid = opened.grid();
        assert_eq!(
            cells(&grid),
            ["store", "workshop", "pcgamingwiki", "guides"]
        );
        assert!(grid.has_class("gdetail__features"));
        assert_eq!(buttons(&grid).len(), 4);
        for button in buttons(&grid) {
            assert!(filled(button.attr("aria-label")));
            assert!(filled(button.attr("title")));
        }
    });
}

#[test]
fn leaves_the_workshop_square_empty_when_the_game_has_none_and_asks_nothing() {
    page_test(async {
        let opened = Opened::with(steam_game(no_workshop())).await;
        let grid = opened.grid();
        assert_eq!(cells(&grid), ["store", "empty", "pcgamingwiki", "guides"]);
        let empty = grid.class("gdetail__features-empty").expect("the square");
        assert_eq!(empty.attr("aria-hidden"), Some("true"));
        assert!(opened.workshop_checks().is_empty());
    });
}

#[test]
fn asks_nothing_when_the_game_has_a_workshop() {
    page_test(async {
        let opened = Opened::with(steam_game(json!({}))).await;
        assert!(opened.workshop_checks().is_empty());
    });
}

#[test]
fn leaves_the_square_empty_while_not_known_asks_main_once_and_shows_it_when_steam_says_yes() {
    page_test(async {
        let unknown = steam_game(json!({ "metadata": { "steamTags": { "tags": ["Action"] } } }));
        let mut opened = Opened::with(unknown.clone()).await;
        assert_eq!(
            cells(&opened.grid()),
            ["store", "empty", "pcgamingwiki", "guides"]
        );
        assert_eq!(opened.workshop_checks(), ["steam:620"]);
        // The same game again (another update of it): not asked again.
        opened
            .render(Game {
                title: "Portal 2 (again)".to_string(),
                ..unknown
            })
            .await;
        assert_eq!(opened.workshop_checks().len(), 1);
        // The answer arrives as the game's own update.
        opened
            .render(steam_game(
                json!({ "metadata": { "steamTags": { "tags": ["Action"], "workshop": true } } }),
            ))
            .await;
        assert_eq!(
            cells(&opened.grid()),
            ["store", "workshop", "pcgamingwiki", "guides"]
        );
        assert_eq!(opened.workshop_checks().len(), 1);
    });
}

#[test]
fn stays_empty_when_main_has_no_answer_the_request_failed() {
    page_test(async {
        let mut opened = Opened::new();
        *opened.api.workshop_check_fails.lock() = Some("offline".to_string());
        opened.render(steam_game(json!({ "metadata": {} }))).await;
        assert_eq!(opened.workshop_checks().len(), 1);
        assert_eq!(
            cells(&opened.grid()),
            ["store", "empty", "pcgamingwiki", "guides"]
        );
    });
}

#[test]
fn asks_nothing_for_a_game_that_is_not_a_steam_game() {
    page_test(async {
        let opened = Opened::with(steam_game(
            json!({ "source": "epic", "externalId": "abc", "metadata": {} }),
        ))
        .await;
        assert!(opened.workshop_checks().is_empty());
    });
}

#[test]
fn shows_nothing_for_a_game_that_is_not_a_steam_game() {
    page_test(async {
        let opened =
            Opened::with(steam_game(json!({ "source": "epic", "externalId": "abc" }))).await;
        assert!(opened.page.host().children.is_empty());
    });
}

#[test]
fn enters_the_grid_on_its_first_square() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.page.run(|| set_focus(STEAM_LINK_FOCUS.links));
        opened.page.settle().await;
        assert_eq!(
            opened.page.run(get_current_focus_key).as_deref(),
            Some(STEAM_LINK_FOCUS.store)
        );
    });
}

#[test]
fn opens_the_link_in_the_viewer_drives_it_with_the_controller_and_closes_it() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.open("guides").await;
        assert_eq!(*opened.api.opened.lock(), [(SteamLinkKind::Guides, 620)]);
        assert!(opened.class("web-viewer").is_some());

        opened.press(Action::Lb).await;
        opened.press(Action::Rb).await;
        opened.press(Action::SectionNext).await;
        opened.press(Action::SectionPrev).await;
        assert_eq!(
            *opened.api.actions.lock(),
            [WebViewerAction::Back, WebViewerAction::Forward]
        );
        let scrolls = opened.api.scrolls.lock().clone();
        assert_eq!(scrolls.len(), 2);
        assert!(scrolls[0] > 0.0);
        assert!(scrolls[1] < 0.0);

        // B on a page with history goes back; on the first page it closes the viewer.
        opened
            .emit(WebViewerState {
                open: true,
                kind: Some(SteamLinkKind::Guides),
                can_go_back: true,
                ..Default::default()
            })
            .await;
        opened.press(Action::Back).await;
        assert_eq!(
            opened.api.actions.lock().last(),
            Some(&WebViewerAction::Back)
        );
        assert_eq!(opened.api.actions.lock().len(), 3);
        assert!(opened.class("web-viewer").is_some());
        opened
            .emit(WebViewerState {
                open: true,
                kind: Some(SteamLinkKind::Guides),
                can_go_forward: true,
                ..Default::default()
            })
            .await;
        opened.press(Action::Back).await;
        assert!(*opened.api.closes.lock() > 0);
        assert!(opened.class("web-viewer").is_none());
    });
}

#[test]
fn closes_when_main_closes_the_page_a_game_started() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.open("store").await;
        assert!(opened.class("web-viewer").is_some());
        assert!(opened.class("gdetail__feature--open").is_some());
        opened.emit(WebViewerState::default()).await;
        assert!(*opened.api.closes.lock() > 0);
        assert!(opened.class("gdetail__feature--open").is_none());
    });
}

#[test]
fn hides_the_page_while_something_else_is_on_top_of_the_viewer_and_shows_it_again() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.open("store").await;
        let last = |opened: &Opened| opened.api.visible.lock().last().copied();
        assert_eq!(last(&opened), Some(true));
        // The system bar's Quick panel (or a dialog that opened by itself) pushes its own layer.
        opened.page.run(|| push_layer("quick-panel", None));
        opened.page.settle().await;
        assert_eq!(last(&opened), Some(false));
        opened.page.run(|| pop_layer("quick-panel"));
        opened.page.settle().await;
        assert_eq!(last(&opened), Some(true));
    });
}

#[test]
fn shows_its_own_button_hints_instead_of_the_game_pages() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.open("store").await;
        let hints = opened.class("hints--web-viewer").expect("the hints").text();
        assert!(hints.contains("Reload"), "{hints}");
        assert!(hints.contains("Open in browser"), "{hints}");
        assert!(opened.class("web-viewer__hints").is_none());
    });
}

#[test]
fn offers_a_link_the_page_asked_for_without_a_click_opened_only_on_request() {
    page_test(async {
        let mut opened = Opened::with(steam_game(json!({}))).await;
        opened.open("store").await;
        assert!(opened.class("web-viewer__held").is_none());
        opened
            .emit(WebViewerState {
                open: true,
                kind: Some(SteamLinkKind::Store),
                held: Some(WebViewerHeld {
                    url: "https://example.com/".to_string(),
                    host: "example.com".to_string(),
                }),
                ..Default::default()
            })
            .await;
        let held = opened.class("web-viewer__held").expect("the held link");
        assert!(held.text().contains("example.com"));
        assert!(opened.api.actions.lock().is_empty());
        let [open, dismiss]: [El; 2] = buttons(&held).try_into().expect("two buttons");
        opened.page.click(Some(open)).await;
        opened.page.click(Some(dismiss)).await;
        assert_eq!(
            *opened.api.actions.lock(),
            [WebViewerAction::OpenLink, WebViewerAction::DismissLink]
        );
    });
}
