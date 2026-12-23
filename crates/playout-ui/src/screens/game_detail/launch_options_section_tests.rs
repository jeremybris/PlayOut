//! The port of LaunchOptionsSection.test.tsx.
//!
//! The Edit sheet's Launch options section: shown for PC games of this PC only, Steam's launch menu switch only for
//! Steam games, a program the user adds and the choice at Play saved as `user.launch` through api.update_game.

#[allow(dead_code)]
#[path = "pc_save_folder_row_tests/api.rs"]
mod api;
#[allow(dead_code)]
#[path = "game_edit_sheet_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::types::Game;
use regex::Regex;
use serde_json::{json, Value};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::game_edit_sheet::GameEditSheet;
use crate::api_ctx::provide_api;
use crate::input::focus::init_focus;

const DIR: &str = "C:\\GOG\\Fallout New Vegas";
const GAME_ID: &str = "gog:1454587428";
const GAME_ONLY: &str = "gog:aaaaaaaaaa";
const STEAM_SWITCH: &str = "Ask Steam which version to start";

/// `makeGame(overrides)`; a null override takes the field away.
fn make_game(overrides: Value) -> Game {
    let mut game = json!({
        "id": GAME_ID,
        "source": "gog",
        "externalId": "1454587428",
        "platformId": "gog",
        "title": "Fallout: New Vegas",
        "sortTitle": "fallout: new vegas",
        "installed": true,
        "installDir": DIR,
        "launch": {
            "kind": "exec",
            "file": format!("{DIR}\\FalloutNVLauncher.exe"),
            "args": [],
            "cwd": DIR
        },
        "tracking": { "mode": "installDir", "installDir": DIR },
        "launchOptions": [{
            "id": GAME_ONLY,
            "name": "Fallout: New Vegas (game only)",
            "spec": { "kind": "exec", "file": format!("{DIR}\\FalloutNV.exe"), "args": [], "cwd": DIR },
            "isPlay": true,
            "source": "store"
        }],
        "launchName": "Fallout: New Vegas",
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(game), Value::Object(overrides)) = (game.as_object_mut(), overrides) {
        for (key, value) in overrides {
            if value.is_null() {
                game.remove(&key);
            } else {
                game.insert(key, value);
            }
        }
    }
    serde_json::from_value(game).expect("a game")
}

/// The sheet open on a game, in a window with the recording API.
struct Sheet {
    page: Page,
    api: Arc<SpyApi>,
}

async fn open_sheet(game: Game) -> Sheet {
    let api = Arc::new(SpyApi::default());
    api.get_metadata_layers.resolves(
        serde_json::from_value(json!({
            "key": "gog-1454587428",
            "scraped": { "title": "Fallout: New Vegas" },
            "cloud": null,
            "local": {}
        }))
        .expect("metadata layers"),
    );
    api.update_game.resolves(make_game(json!({})));
    api.choose_file
        .resolves(Some("D:\\Tools\\MO2\\ModOrganizer.exe".to_string()));
    let mut page = Page::new(move || {
        rsx! {
            GameEditSheet { game: game.clone(), on_close: |_: ()| {} }
        }
    });
    page.run(|| {
        provide_api(api.clone());
        init_focus();
    });
    page.render();
    page.settle().await;
    Sheet { page, api }
}

fn row_label(row: &El) -> Option<String> {
    row.class("u-grow").map(|label| label.text())
}

impl Sheet {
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

    fn switch(&self, label: &str) -> Option<El> {
        self.page
            .host()
            .first(|el| el.attr("role") == Some("switch") && el.attr("aria-label") == Some(label))
    }

    fn section(&self) -> Option<El> {
        self.page
            .host()
            .all(&|el| el.has_class("gsheet__section"))
            .into_iter()
            .find(|section| {
                section
                    .class("gsheet__title")
                    .is_some_and(|title| title.text().starts_with("Launch options"))
            })
    }

    fn rows(&self) -> Vec<El> {
        self.section()
            .map(|section| section.all(&|el| el.attr("role") == Some("menuitem")))
            .unwrap_or_default()
    }

    fn row_labels(&self) -> Vec<String> {
        self.rows().iter().filter_map(row_label).collect()
    }

    fn row(&self, label: &str) -> Option<El> {
        self.rows()
            .into_iter()
            .find(|row| row_label(row).as_deref() == Some(label))
    }

    /// The option's name field, while one is edited.
    fn name_field(&self) -> El {
        self.section()
            .and_then(|section| section.first(|el| el.tag == "input"))
            .expect("the name field")
    }

    async fn type_name(&mut self, value: &str) {
        let field = self.name_field();
        self.page.input(Some(field), value).await;
    }

    /// The "When I press Play" row.
    fn select(&self) -> El {
        self.page
            .host()
            .first(|el| {
                el.attr("role") == Some("group")
                    && el.attr("aria-label") == Some("When I press Play")
            })
            .expect("the choice at Play")
    }

    async fn previous_choice(&mut self) {
        let previous = self
            .select()
            .first(|el| el.attr("aria-label") == Some("Previous option"));
        self.page.click(previous).await;
    }

    /// `api.updateGame.mock.calls`, as plain values: the id and the patch.
    fn updates(&self) -> Vec<Value> {
        self.api
            .update_game
            .calls
            .lock()
            .iter()
            .map(|(id, patch)| json!([id, patch]))
            .collect()
    }
}

#[test]
fn lists_the_options_of_a_pc_game_no_steam_switch_outside_steam() {
    page_test(async {
        let sheet = open_sheet(make_game(json!({}))).await;
        assert_eq!(
            sheet.row_labels(),
            ["Fallout: New Vegas", "Fallout: New Vegas (game only)"]
        );
        assert!(sheet.switch(STEAM_SWITCH).is_none());
        assert!(sheet.button("Add a program").is_some());
    });
}

#[test]
fn is_not_shown_for_a_rom_game_steam_games_get_the_launch_menu_switch() {
    page_test(async {
        let sheet = open_sheet(make_game(json!({
            "source": "rom",
            "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\r\\a.sfc" }
        })))
        .await;
        assert!(sheet.section().is_none());

        let mut sheet = open_sheet(make_game(json!({
            "id": "steam:976730",
            "source": "steam",
            "launch": { "kind": "uri", "uri": "steam://rungameid/976730" },
            "launchOptions": null
        })))
        .await;
        let toggle = sheet.switch(STEAM_SWITCH);
        assert!(toggle.is_some());
        sheet.page.click(toggle).await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.updates(),
            [json!(["steam:976730", { "user": { "launch": { "steamDialog": true } } }])]
        );
    });
}

#[test]
fn adds_a_program_the_user_picks_and_saves_it_with_the_sheet() {
    page_test(async {
        let mut sheet = open_sheet(make_game(json!({}))).await;
        sheet.click_button("Add a program").await;
        let asked = sheet.api.choose_file.calls.lock().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0]
                .as_ref()
                .and_then(|options| options.default_path.as_deref()),
            Some(DIR)
        );
        sheet.click_button("Done").await;
        assert_eq!(
            sheet.row_labels(),
            [
                "Fallout: New Vegas",
                "Fallout: New Vegas (game only)",
                "ModOrganizer"
            ]
        );
        sheet.click_button("Save").await;
        let mut added = sheet.updates()[0][1]["user"]["launch"]["added"].clone();
        let id = added[0]["id"].take();
        let user_id = Regex::new("^user:[0-9a-f-]{36}$").expect("a pattern");
        assert!(id.as_str().is_some_and(|id| user_id.is_match(id)), "{id}");
        assert_eq!(
            added,
            json!([{
                "id": null,
                "name": "ModOrganizer",
                "spec": {
                    "kind": "exec",
                    "file": "D:\\Tools\\MO2\\ModOrganizer.exe",
                    "args": [],
                    "cwd": "D:\\Tools\\MO2"
                },
                "isPlay": true,
                "source": "user"
            }])
        );
    });
}

#[test]
fn lets_an_added_programs_name_be_emptied_a_blank_name_saves_as_the_exe_name() {
    page_test(async {
        let mut sheet = open_sheet(make_game(json!({}))).await;
        sheet.click_button("Add a program").await;
        sheet.type_name("").await;
        assert_eq!(sheet.name_field().attr("value").unwrap_or_default(), "");
        sheet.type_name("   ").await;
        sheet.click_button("Done").await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.updates()[0][1]["user"]["launch"]["added"][0]["name"],
            "ModOrganizer"
        );
    });
}

#[test]
fn ask_every_time_clears_the_remembered_choice_hiding_an_option_drops_it() {
    page_test(async {
        let remembered = json!({ "user": { "launch": { "defaultId": GAME_ONLY } } });
        let mut sheet = open_sheet(make_game(remembered.clone())).await;
        assert!(sheet
            .select()
            .text()
            .contains("Start Fallout: New Vegas (game only)"));
        sheet.previous_choice().await;
        sheet.previous_choice().await;
        assert!(sheet.select().text().contains("Ask every time"));
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.updates(),
            [json!([GAME_ID, { "user": { "launch": { "alwaysAsk": true } } }])]
        );

        let mut sheet = open_sheet(make_game(remembered)).await;
        let row = sheet.row("Fallout: New Vegas (game only)");
        sheet.page.click(row).await;
        let hide = sheet.switch("Hide this option");
        sheet.page.click(hide).await;
        sheet.click_button("Done").await;
        sheet.click_button("Save").await;
        assert_eq!(
            sheet.updates(),
            [json!([GAME_ID, { "user": { "launch": { "hidden": [GAME_ONLY] } } }])]
        );
    });
}
