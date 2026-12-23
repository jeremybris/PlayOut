//! The port of GameEditSheet.test.tsx.
//!
//! The Edit sheet's Genres & Tags dropdown: it lists the Filters › Genre choices ticked as the game has them, a row
//! toggles in the form, B closes the list back to the field, and Save sends the plain 'genres' / 'tags' edits through
//! api.set_metadata_edit (the core's metadata cloud then suggests them, as any saved field). Reset puts both back.
//!
//! The popup under the search box is placed from a measurement and Enter in the box asks for `document.activeElement`:
//! the tests of both run in a window with a document (open_with_document).

mod api;
mod page;

use std::collections::HashSet;
use std::sync::Arc;

use dioxus::html::input_data::keyboard_types::{Code, Key};
use dioxus::prelude::*;
use playout_shared::metadata_edit::MetadataLayers;
use playout_shared::types::Game;
use serde_json::{json, Value};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::game_edit_sheet::GameEditSheet;
use crate::api_ctx::provide_api;
use crate::input::actions::{dispatch_action, Action, ActionSource};
use crate::input::focus::{get_current_focus_key, init_focus, set_focus};
use crate::state::ui::{InputMethod, UI_STORE};

fn layers_json() -> Value {
    json!({
        "key": "steam-620",
        "scraped": {
            "title": "Portal 2",
            "genres": ["Role-playing (RPG)", "Indie"],
            "tags": ["Sci-fi", "RPG", "Atmospheric"]
        },
        "cloud": null,
        "local": {}
    })
}

fn layers_of(value: Value) -> MetadataLayers {
    serde_json::from_value(value).expect("metadata layers")
}

/// `{ ...game, ...over }`: Portal 2, with the fields of `over` in place of its own.
fn game_with(over: Value) -> Game {
    let mut game = json!({
        "id": "g1",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "hidden": false,
        "favorite": false,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "spawned" },
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadataStatus": "done",
        "user": {},
        "media": {},
        "metadata": {
            "genres": ["Role-playing (RPG)", "Indie"],
            "steamTags": { "tags": ["Sci-fi", "RPG", "Atmospheric"] }
        }
    });
    if let (Some(game), Value::Object(over)) = (game.as_object_mut(), over) {
        game.extend(over);
    }
    serde_json::from_value(game).expect("a game")
}

/// The sheet open on a game, in a window with the recording API.
struct Sheet {
    page: Page,
    api: Arc<SpyApi>,
}

async fn open_with(game: Game, layers: MetadataLayers, input: InputMethod) -> Sheet {
    open_in(|page| page, game, layers, input).await
}

/// `prepare`: what the window gets before anything runs in it.
async fn open_in(
    prepare: fn(Page) -> Page,
    game: Game,
    layers: MetadataLayers,
    input: InputMethod,
) -> Sheet {
    let api = Arc::new(SpyApi::new(layers, game.clone()));
    let mut page = prepare(Page::new(move || {
        rsx! {
            GameEditSheet { game: game.clone(), on_close: |_: ()| {} }
        }
    }));
    page.run(|| {
        provide_api(api.clone());
        init_focus();
        UI_STORE.set_input_method(input);
    });
    page.render();
    page.settle().await;
    Sheet { page, api }
}

async fn open_sheet() -> Sheet {
    let sheet = open_with(
        game_with(json!({})),
        layers_of(layers_json()),
        InputMethod::Keyboard,
    )
    .await;
    sheet.field();
    sheet
}

/// [`open_sheet`] in a window that measures and knows its active element.
async fn open_with_document() -> Sheet {
    let sheet = open_in(
        Page::with_document,
        game_with(json!({})),
        layers_of(layers_json()),
        InputMethod::Keyboard,
    )
    .await;
    sheet.field();
    sheet
}

impl Sheet {
    fn field(&self) -> El {
        self.page
            .host()
            .first(|el| {
                el.attr("aria-haspopup") == Some("listbox")
                    && el
                        .attr("aria-label")
                        .is_some_and(|label| label.starts_with("Genres & Tags"))
            })
            .expect("the Genres & Tags field")
    }

    fn listbox(&self, label: &str) -> Option<El> {
        self.page
            .host()
            .first(|el| el.attr("role") == Some("listbox") && el.attr("aria-label") == Some(label))
    }

    fn list(&self) -> Option<El> {
        self.listbox("Genres & Tags")
    }

    fn rows(&self) -> Vec<El> {
        self.list()
            .expect("the open list")
            .all(&|el| el.attr("role") == Some("menuitem"))
    }

    fn row(&self, label: &str) -> Option<El> {
        self.rows().into_iter().find(|row| row.text() == label)
    }

    fn ticked(&self) -> Vec<String> {
        self.rows()
            .iter()
            .filter(|row| row.attr("aria-current") == Some("true"))
            .map(El::text)
            .collect()
    }

    fn button(&self, text: &str) -> Option<El> {
        self.page.host().first(|el| {
            (el.tag == "button" || el.attr("role") == Some("button"))
                && (el.text() == text || el.attr("aria-label") == Some(text))
        })
    }

    async fn click_button(&mut self, text: &str) {
        let button = self.button(text);
        self.page.click(button).await;
    }

    async fn click_row(&mut self, label: &str) {
        let row = self.row(label);
        self.page.click(row).await;
    }

    async fn focus(&mut self, key: &str) {
        self.page.run(|| set_focus(key));
        self.page.settle().await;
    }

    async fn press(&mut self, action: Action, source: ActionSource) {
        self.page.run(|| {
            dispatch_action(action, source);
        });
        self.page.settle().await;
    }

    fn focused(&self) -> Option<String> {
        self.page.run(get_current_focus_key)
    }

    /// Focus the field (as the controller or the pointer's hover does) and open its list.
    async fn open_list(&mut self) {
        self.focus("gedit:genresTags").await;
        let field = self.field();
        self.page.click(Some(field)).await;
        assert!(self.list().is_some());
    }

    /// `api.setMetadataEdit.mock.calls`, as plain values: the id, the edit and the cleared fields.
    fn edits(&self) -> Vec<Value> {
        self.api
            .edits
            .lock()
            .iter()
            .map(|(id, edit, clear)| json!([id, edit, clear]))
            .collect()
    }

    fn search_box(&self) -> El {
        self.page
            .host()
            .first(|el| el.tag == "input" && el.attr("aria-label") == Some("Search genres & tags"))
            .expect("the search box")
    }

    fn body(&self) -> String {
        self.page.host().text()
    }

    /// The Controls row `n`.
    fn controls(&self, n: usize) -> Option<El> {
        let label = format!("Controls {n}");
        self.group(&label)
    }

    fn group(&self, label: &str) -> Option<El> {
        self.page
            .host()
            .first(|el| el.attr("role") == Some("group") && el.attr("aria-label") == Some(label))
    }

    fn shown(&self, n: usize) -> String {
        shown_in(&self.controls(n).expect("a controls row"))
    }

    fn all_shown(&self) -> [String; 3] {
        [self.shown(1), self.shown(2), self.shown(3)]
    }

    async fn next(&mut self, n: usize) {
        let next = next_in(&self.controls(n).expect("a controls row"));
        self.page.click(next).await;
    }

    async fn pick(&mut self, n: usize, label: &str) {
        for _ in 0..8 {
            if self.shown(n) == label {
                break;
            }
            self.next(n).await;
        }
        assert_eq!(self.shown(n), label);
    }

    /// Where the Controls field says its value comes from.
    fn controls_origin(&self) -> String {
        self.page
            .host()
            .all(&|el| el.has_class("gedit__field"))
            .into_iter()
            .find(|field| {
                field
                    .first(|el| el.attr("aria-label") == Some("Controls 1"))
                    .is_some()
            })
            .and_then(|field| field.class("gedit__origin"))
            .expect("the origin of the controls")
            .text()
    }
}

fn shown_in(select: &El) -> String {
    select
        .class("select__value")
        .expect("the shown value")
        .text()
}

fn next_in(select: &El) -> Option<El> {
    select.first(|el| el.tag == "button" && el.attr("aria-label") == Some("Next option"))
}

// ---- Edit sheet > Genres & Tags ------------------------------------------------------------------------------------

#[test]
fn replaces_the_two_text_fields_with_one_dropdown_ticked_as_the_game_has_them() {
    page_test(async {
        let mut sheet = open_sheet().await;
        for label in ["Genres", "Tags"] {
            assert!(sheet
                .page
                .host()
                .first(|el| el.attr("aria-label") == Some(label))
                .is_none());
        }
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +2");
        sheet.open_list().await;
        let list = sheet.list().expect("the open list");
        assert_eq!(list.attr("aria-multiselectable"), Some("true"));
        // The choices (alphabetical), then the game's own others after the separator.
        assert_eq!(
            sheet.ticked(),
            [
                "Role Playing Game (RPG)",
                "Science Fiction",
                "Atmospheric",
                "Indie"
            ]
        );
        assert!(list
            .first(|el| el.attr("role") == Some("separator"))
            .is_some());
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:menu:rpg")
        );
    });
}

#[test]
fn toggles_rows_b_closes_back_to_the_field_and_save_sends_the_genres_and_tags_edits() {
    page_test(async {
        let mut sheet = open_sheet().await;
        sheet.open_list().await;
        // A on the focused row (RPG, the first ticked) unticks it; a click ticks Puzzle.
        sheet.press(Action::Accept, ActionSource::Gamepad).await;
        sheet.click_row("Puzzle").await;
        assert!(sheet.list().is_some());
        assert_eq!(
            sheet.ticked(),
            ["Puzzle", "Science Fiction", "Atmospheric", "Indie"]
        );
        sheet.press(Action::Back, ActionSource::Keyboard).await;
        assert!(sheet.list().is_none());
        assert_eq!(sheet.focused().as_deref(), Some("gedit:genresTags"));
        assert_eq!(sheet.field().text(), "Indie, Puzzle +2");
        assert_eq!(
            sheet
                .page
                .host()
                .class("gedit__origin--changed")
                .map(|el| el.text())
                .as_deref(),
            Some("Changed")
        );
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.edits(),
            [json!([
                "g1",
                { "genres": ["Indie", "Puzzle"], "tags": ["Sci-fi", "Atmospheric"] },
                []
            ])]
        );
    });
}

#[test]
fn saves_nothing_for_a_dropdown_opened_and_closed_or_a_row_toggled_twice() {
    page_test(async {
        let mut sheet = open_sheet().await;
        sheet.open_list().await;
        sheet.click_row("Indie").await;
        sheet.click_row("Indie").await;
        sheet.press(Action::Back, ActionSource::Keyboard).await;
        sheet.click_button("Save").await;
        assert!(sheet.edits().is_empty());
        assert!(sheet.api.updates.lock().is_empty());
    });
}

#[test]
fn reset_puts_back_both_the_genres_and_the_tags() {
    page_test(async {
        let mut sheet = open_sheet().await;
        sheet.open_list().await;
        sheet.click_row("Role Playing Game (RPG)").await;
        sheet.click_row("Action").await;
        sheet.press(Action::Back, ActionSource::Keyboard).await;
        sheet.click_button("Reset genres & tags").await;
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +2");
        assert!(sheet.button("Reset genres & tags").is_none());
        sheet.click_button("Save").await;
        assert!(sheet.edits().is_empty());
    });
}

// ---- Edit sheet > Genres & Tags search -----------------------------------------------------------------------------

impl Sheet {
    fn suggestion_list(&self) -> Option<El> {
        self.listbox("Matching genres & tags")
    }

    fn suggestions(&self) -> Vec<String> {
        self.suggestion_list()
            .map(|list| list.all(&|el| el.attr("role") == Some("menuitem")))
            .unwrap_or_default()
            .iter()
            .map(El::text)
            .collect()
    }

    /// The box's `value`.
    fn search_text(&self) -> String {
        self.search_box()
            .attr("value")
            .unwrap_or_default()
            .to_string()
    }

    async fn type_text(&mut self, text: &str) {
        let field = self.search_box();
        self.page.focus(&field);
        self.page.input(Some(field), text).await;
    }

    async fn box_key(&mut self, key: Key, code: Code) {
        let field = self.search_box();
        self.page.key(Some(field), key, code).await;
    }
}

#[test]
fn shows_nothing_for_an_empty_box_the_matches_as_one_types_and_a_line_when_nothing_matches() {
    page_test(async {
        let mut sheet = open_with_document().await;
        assert_eq!(
            sheet.search_box().attr("placeholder"),
            Some("Type a genre or tag…")
        );
        assert!(sheet.suggestion_list().is_none());
        sheet.type_text("pu").await;
        // Names the game has (RPG, Indie, ...) are left out; starts-with first.
        assert_eq!(sheet.suggestions(), ["Puzzle", "Puzzle Platformer"]);
        sheet.type_text("rpg").await;
        assert_eq!(
            sheet.suggestions(),
            ["Action RPG", "Japan Role Playing Game"]
        );
        sheet.type_text("zzz").await;
        assert!(sheet.suggestions().is_empty());
        assert_eq!(
            sheet.suggestion_list().expect("the open list").text(),
            "No matching genre or tag"
        );
        sheet.type_text("").await;
        assert!(sheet.suggestion_list().is_none());
    });
}

#[test]
fn a_click_adds_the_one_picked_as_the_dropdown_would_clears_the_box_and_closes_the_list() {
    page_test(async {
        let mut sheet = open_with_document().await;
        sheet.type_text("puz").await;
        let puzzle = sheet
            .suggestion_list()
            .expect("the open list")
            .first(|el| el.attr("role") == Some("menuitem") && el.text() == "Puzzle");
        sheet.page.click(puzzle).await;
        assert!(sheet.suggestion_list().is_none());
        assert_eq!(sheet.search_text(), "");
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +3");
        sheet.open_list().await;
        assert_eq!(
            sheet.ticked(),
            [
                "Puzzle",
                "Role Playing Game (RPG)",
                "Science Fiction",
                "Atmospheric",
                "Indie"
            ]
        );
        sheet.press(Action::Back, ActionSource::Keyboard).await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.edits(),
            [json!([
                "g1",
                { "genres": ["Role-playing (RPG)", "Indie", "Puzzle"] },
                []
            ])]
        );
    });
}

#[test]
fn enter_picks_the_first_suggestion() {
    page_test(async {
        let mut sheet = open_with_document().await;
        sheet.type_text("rpg").await;
        sheet.box_key(Key::Enter, Code::Enter).await;
        assert!(sheet.suggestion_list().is_none());
        assert_eq!(sheet.search_text(), "");
        sheet.open_list().await;
        assert!(sheet.ticked().iter().any(|label| label == "Action RPG"));
    });
}

#[test]
fn down_goes_into_the_list_a_picks_and_b_closes_the_list_first() {
    page_test(async {
        let mut sheet = open_with_document().await;
        sheet.type_text("pu").await;
        sheet.focus("gedit:genresTags:search:box").await;
        sheet.press(Action::Down, ActionSource::Gamepad).await;
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:item:puzzle")
        );
        sheet.press(Action::Up, ActionSource::Gamepad).await;
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:box")
        );
        sheet.press(Action::Back, ActionSource::Gamepad).await;
        assert!(sheet.suggestion_list().is_none());
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:box")
        );
        sheet.type_text("puzzle p").await;
        sheet.focus("gedit:genresTags:search:box").await;
        sheet.press(Action::Down, ActionSource::Gamepad).await;
        sheet.press(Action::Accept, ActionSource::Gamepad).await;
        assert!(sheet.suggestion_list().is_none());
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +3");
    });
}

#[test]
fn one_escape_typed_in_the_box_closes_the_list_and_leaves_the_sheet_open() {
    page_test(async {
        let mut sheet = open_with_document().await;
        sheet.type_text("pu").await;
        assert!(sheet.suggestion_list().is_some());
        sheet.box_key(Key::Escape, Code::Escape).await;
        assert!(sheet.suggestion_list().is_none());
        assert!(sheet.button("Save").is_some());
    });
}

#[test]
fn enter_with_the_list_closed_shows_it_again_instead_of_adding_an_unseen_match() {
    page_test(async {
        let mut sheet = open_with_document().await;
        sheet.type_text("pu").await;
        sheet.box_key(Key::Escape, Code::Escape).await;
        sheet.page.focus(&sheet.search_box());
        sheet.box_key(Key::Enter, Code::Enter).await;
        assert_eq!(sheet.suggestions(), ["Puzzle", "Puzzle Platformer"]);
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +2");
        sheet.box_key(Key::Enter, Code::Enter).await;
        assert!(sheet.suggestion_list().is_none());
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +3");
    });
}

/// Not in the original: the box in a window without a page.
#[test]
fn the_search_box_takes_text_and_escape_in_it_leaves_the_sheet_open() {
    page_test(async {
        let mut sheet = open_sheet().await;
        assert_eq!(
            sheet.search_box().attr("placeholder"),
            Some("Type a genre or tag…")
        );
        assert!(sheet.listbox("Matching genres & tags").is_none());
        let field = sheet.search_box();
        sheet.page.input(Some(field), "pu").await;
        assert_eq!(sheet.search_box().attr("value"), Some("pu"));
        // Typing brings the focus to the box.
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:box")
        );
        let field = sheet.search_box();
        sheet.page.key(Some(field), Key::Escape, Code::Escape).await;
        assert!(sheet.button("Save").is_some());
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +2");
    });
}

impl Sheet {
    fn osk(&self) -> Option<El> {
        self.page.host().class("osk")
    }

    fn osk_list(&self) -> El {
        self.osk()
            .and_then(|osk| osk.class("gedit-tags-osk"))
            .expect("the matches on the keyboard")
    }

    fn osk_matches(&self) -> Vec<String> {
        self.osk_list()
            .all(&|el| el.attr("role") == Some("option"))
            .iter()
            .map(El::text)
            .collect()
    }

    async fn type_key(&mut self, char: &str) {
        let key = self.osk().and_then(|osk| {
            osk.first(|el| el.has_class("osk__key") && el.attr("aria-label") == Some(char))
        });
        self.page.click(key).await;
    }
}

async fn open_keyboard() -> Sheet {
    let mut sheet = open_with(
        game_with(json!({})),
        layers_of(layers_json()),
        InputMethod::Gamepad,
    )
    .await;
    sheet.focus("gedit:genresTags:search:box").await;
    sheet.press(Action::Accept, ActionSource::Gamepad).await;
    assert!(sheet.osk().is_some());
    sheet
}

#[test]
fn the_on_screen_keyboard_shows_the_matches_while_typing_before_done() {
    page_test(async {
        let mut sheet = open_keyboard().await;
        assert!(sheet.osk_matches().is_empty());
        sheet.type_key("p").await;
        sheet.type_key("u").await;
        assert_eq!(sheet.osk_matches(), ["Puzzle", "Puzzle Platformer"]);
        for _ in 0..4 {
            sheet.type_key("z").await;
        }
        assert!(sheet.osk_matches().is_empty());
        assert_eq!(sheet.osk_list().text(), "No matching genre or tag");
    });
}

#[test]
fn a_on_a_match_adds_it_closes_the_keyboard_and_clears_the_box() {
    page_test(async {
        let mut sheet = open_keyboard().await;
        sheet.type_key("p").await;
        sheet.type_key("u").await;
        sheet.focus("gedit:genresTags:search:osk:puzzle").await;
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:osk:puzzle")
        );
        sheet.press(Action::Accept, ActionSource::Gamepad).await;
        assert!(sheet.osk().is_none());
        assert_eq!(sheet.search_box().attr("value").unwrap_or_default(), "");
        assert!(sheet.listbox("Matching genres & tags").is_none());
        assert_eq!(sheet.field().text(), "Role Playing Game (RPG), Indie +3");
        assert_eq!(
            sheet.focused().as_deref(),
            Some("gedit:genresTags:search:box")
        );
    });
}

// ---- Edit sheet > Difficulty of a tool (Steam tag Utilities) -------------------------------------------------------

#[test]
fn describes_the_tools_label_as_the_default_and_offers_only_the_five_levels_besides() {
    page_test(async {
        let tool = game_with(json!({
            "id": "g2",
            "title": "Wallpaper Engine",
            "launch": { "kind": "uri", "uri": "steam://rungameid/431960" },
            "metadata": { "genres": ["Casual"], "steamTags": { "tags": ["Utilities", "Casual"] } }
        }));
        let layers = layers_of(json!({
            "key": "steam-431960",
            "scraped": { "title": "Wallpaper Engine", "genres": ["Casual"] },
            "cloud": null,
            "local": {}
        }));
        let mut sheet = open_with(tool, layers, InputMethod::Keyboard).await;
        let difficulty = |sheet: &Sheet| {
            sheet
                .group("Filters › Difficulty")
                .expect("the difficulty list")
        };
        let default = "Default (N/A (Tools), from the Utilities tag)";
        assert_eq!(shown_in(&difficulty(&sheet)), default);
        let mut seen = HashSet::from([default.to_string()]);
        for _ in 0..6 {
            let next = next_in(&difficulty(&sheet));
            sheet.page.click(next).await;
            seen.insert(shown_in(&difficulty(&sheet)));
        }
        // The choices cycle: Default, then the five levels; N/A (Tools) is not one to pick.
        let expected: HashSet<String> = [default, "Story", "Easy", "Medium", "Hard", "Impossible"]
            .map(str::to_string)
            .into();
        assert_eq!(seen, expected);
    });
}

// ---- Edit sheet > Controls -----------------------------------------------------------------------------------------

/// The seven options of every row, in the list's order.
const CONTROLS: [&str; 7] = [
    "None",
    "Full Controller Support",
    "Partial Controller Support",
    "Mouse & Keyboard",
    "VR",
    "Touch",
    "Lightgun",
];

#[test]
fn is_three_identical_rows_of_the_seven_options_and_save_sends_the_picks_as_the_controls_edit() {
    page_test(async {
        let mut sheet = open_sheet().await;
        // One list per row, no other controls list.
        assert!(sheet.group("Controls").is_none());
        assert!(sheet.controls(4).is_none());
        // A game without controls data shows Mouse & Keyboard, then None.
        assert_eq!(sheet.all_shown(), ["Mouse & Keyboard", "None", "None"]);
        for n in 1..=3 {
            let mut seen = vec![sheet.shown(n)];
            for _ in 0..6 {
                sheet.next(n).await;
                seen.push(sheet.shown(n));
            }
            // The same seven options in every row (it wraps round after Lightgun).
            let start = CONTROLS
                .iter()
                .position(|option| *option == seen[0])
                .expect("one of the options");
            let expected = [&CONTROLS[start..], &CONTROLS[..start]].concat();
            assert_eq!(seen, expected);
            sheet.next(n).await;
        }
        sheet.pick(1, "Full Controller Support").await;
        sheet.pick(2, "Mouse & Keyboard").await;
        sheet.pick(3, "VR").await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.edits(),
            [json!([
                "g1",
                { "controls": { "controller": "full", "vr": "supported", "keyboard": true } },
                []
            ])]
        );
    });
}

#[test]
fn saves_lightgun_alone_as_a_light_gun_game() {
    page_test(async {
        let mut sheet = open_sheet().await;
        sheet.pick(1, "Lightgun").await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.edits(),
            [json!([
                "g1",
                { "controls": { "controller": "none", "vr": "none", "lightgun": true } },
                []
            ])]
        );
    });
}

#[test]
fn does_not_save_controls_the_user_left_alone_or_only_moved_between_rows() {
    page_test(async {
        let mut sheet = open_sheet().await;
        // Mouse & Keyboard moved from row 1 to row 3: the same set.
        sheet.pick(3, "Mouse & Keyboard").await;
        sheet.pick(1, "None").await;
        sheet.click_button("Save").await;
        for call in sheet.edits() {
            assert!(call[1].get("controls").is_none(), "{call}");
        }
    });
}

#[test]
fn says_what_three_none_rows_do() {
    page_test(async {
        let mut sheet = open_sheet().await;
        assert!(!sheet.body().contains("All three None"));
        sheet.pick(1, "None").await;
        assert!(sheet.body().contains("All three None"));
    });
}

#[test]
fn with_no_own_controls_edit_three_none_rows_save_nothing_say_so_and_are_not_marked_changed() {
    page_test(async {
        let mut sheet = open_sheet().await;
        sheet.pick(1, "None").await;
        assert!(sheet.body().contains("nothing is saved"));
        assert!(!sheet.body().contains("Save removes your controls edit"));
        assert_ne!(sheet.controls_origin(), "Changed");
        // Reset still brings the rows back.
        assert!(sheet.button("Reset controls").is_some());
        sheet.click_button("Save").await;
        assert!(sheet.edits().is_empty());
    });
}

#[test]
fn with_an_own_controls_edit_three_none_rows_are_changed_and_save_removes_the_edit() {
    page_test(async {
        let mut layers = layers_json();
        layers["local"] =
            json!({ "controls": { "controller": "none", "vr": "none", "lightgun": true } });
        let mut sheet = open_with(
            game_with(json!({})),
            layers_of(layers),
            InputMethod::Keyboard,
        )
        .await;
        assert_eq!(sheet.all_shown(), ["Lightgun", "None", "None"]);
        sheet.pick(1, "None").await;
        assert!(sheet.body().contains("Save removes your controls edit"));
        assert_eq!(sheet.controls_origin(), "Changed");
        sheet.click_button("Save").await;
        assert_eq!(sheet.edits(), [json!(["g1", {}, ["controls"]])]);
    });
}

#[test]
fn keeps_each_row_named_beside_a_long_choice() {
    page_test(async {
        let sheet = open_sheet().await;
        for n in 1..=3 {
            let row = sheet.controls(n).expect("a controls row");
            // The row class the sheet lays out.
            assert!(row.has_class("gedit__controls-row"));
            assert_eq!(
                row.class("control__label").expect("the row's name").text(),
                format!("Controls {n}")
            );
        }
    });
}

// ---- Edit sheet > Controls of a console game -----------------------------------------------------------------------

async fn open_rom() -> Sheet {
    let rom = game_with(json!({
        "id": "r1",
        "title": "Duck Hunt",
        "source": "rom",
        "launch": { "kind": "emulator", "systemId": "nes", "romPath": "C:/roms/nes/Duck Hunt.nes" },
        "metadata": {}
    }));
    let layers = layers_of(json!({
        "key": "rom-duck-hunt",
        "scraped": { "title": "Duck Hunt" },
        "cloud": null,
        "local": {}
    }));
    open_with(rom, layers, InputMethod::Keyboard).await
}

#[test]
fn shows_the_three_rows_starting_on_full_controller_support_with_the_console_note() {
    page_test(async {
        let sheet = open_rom().await;
        assert_eq!(
            sheet.all_shown(),
            ["Full Controller Support", "None", "None"]
        );
        assert!(sheet
            .body()
            .contains("A console game's badge always shows Pad"));
    });
}

#[test]
fn saves_lightgun_picked_beside_the_controller_and_nothing_when_left_alone() {
    page_test(async {
        let mut sheet = open_rom().await;
        sheet.click_button("Save").await;
        assert!(sheet.edits().is_empty());
        sheet.pick(2, "Lightgun").await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.edits(),
            [json!([
                "r1",
                { "controls": { "controller": "full", "vr": "none", "lightgun": true } },
                []
            ])]
        );
    });
}
