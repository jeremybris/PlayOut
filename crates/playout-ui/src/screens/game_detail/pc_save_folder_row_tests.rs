//! The port of PcSaveFolderRow.test.tsx.
//!
//! The Edit sheet's Save folder row (PC Saves): shown for a game the user added only, with its folder or Not set, the
//! last copy, and the two answers when a question is open; Choose checks the folder's size first (above 100 MB it
//! asks).

mod api;
#[allow(dead_code)]
#[path = "game_edit_sheet_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::api::SaveConflictKeep;
use playout_shared::pc_saves::{
    PcSaveFolderCheck, PcSaveView, PcSaveViewConfirm, PcSaveViewConflict,
};
use playout_shared::types::Game;
use regex::Regex;
use serde_json::{json, Value};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::game_edit_sheet::GameEditSheet;
use super::pc_save_folder_row::PcSaveFolderRow;
use crate::api_ctx::provide_api;
use crate::input::focus::init_focus;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

const GAME_ID: &str = "manual:hk";
const FOLDER: &str = "C:\\Saves\\HK";

/// The game, with the fields of `over` in place of its own.
fn game_with(over: Value) -> Game {
    let mut game = json!({
        "id": GAME_ID,
        "source": "manual",
        "externalId": "hk",
        "platformId": "windows",
        "title": "Hollow Knight",
        "sortTitle": "hollow knight",
        "installed": true,
        "hidden": false,
        "favorite": false,
        "launch": { "kind": "exec", "file": "C:\\Games\\HK\\hollow_knight.exe", "args": [] },
        "tracking": { "mode": "spawned" },
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadataStatus": "done",
        "user": {},
        "media": {},
        "metadata": {}
    });
    if let (Some(game), Value::Object(over)) = (game.as_object_mut(), over) {
        game.extend(over);
    }
    serde_json::from_value(game).expect("a game")
}

fn view() -> PcSaveView {
    PcSaveView {
        game_id: GAME_ID.to_string(),
        feature_on: true,
        folder: None,
        copy_dir: None,
        synced_at: None,
        copy_machine: None,
        pending: false,
        error: None,
        conflict: None,
        confirm: None,
        running: false,
    }
}

fn view_with_folder() -> PcSaveView {
    PcSaveView {
        folder: Some(FOLDER.to_string()),
        ..view()
    }
}

/// A window with the recording API.
struct Opened {
    page: Page,
    api: Arc<SpyApi>,
}

impl Opened {
    async fn new(shown: PcSaveView, root: impl Fn() -> Element + Clone + 'static) -> Self {
        let api = Arc::new(SpyApi::default());
        api.get_metadata_layers.resolves(
            serde_json::from_value(json!({
                "key": "manual-hk",
                "scraped": { "title": "Hollow Knight" },
                "cloud": null,
                "local": {}
            }))
            .expect("metadata layers"),
        );
        api.get_pc_saves.resolves(Some(shown));
        let mut page = Page::new(root);
        page.run(|| {
            provide_api(api.clone());
            init_focus();
        });
        page.render();
        page.settle().await;
        Self { page, api }
    }

    /// `renderRow(view)`.
    async fn row(shown: PcSaveView) -> Self {
        Self::new(shown, || {
            rsx! {
                PcSaveFolderRow {
                    game: game_with(json!({})),
                    focus_key: |name: String| format!("t:{name}"),
                }
            }
        })
        .await
    }

    /// The Edit sheet of `game`.
    async fn sheet(game: Game) -> Self {
        Self::new(view(), move || {
            rsx! {
                GameEditSheet { game: game.clone(), on_close: |_: ()| {} }
            }
        })
        .await
    }

    fn text(&self) -> String {
        self.page.host().text()
    }

    fn button(&self, label: &str) -> Option<El> {
        self.page.host().first(|el| {
            el.tag == "button" && (el.text() == label || el.attr("aria-label") == Some(label))
        })
    }

    fn disabled(&self, label: &str) -> bool {
        self.button(label)
            .expect("the button")
            .attr("disabled")
            .is_some()
    }

    async fn click(&mut self, label: &str) {
        let button = self.button(label);
        self.page.click(button).await;
    }

    /// `api.setPcSaveFolder.mock.calls`.
    fn folders_set(&self) -> Vec<(String, Option<String>)> {
        self.api.set_pc_save_folder.calls.lock().clone()
    }
}

#[test]
fn shows_not_set_with_copy_now_and_clear_off() {
    page_test(async {
        let row = Opened::row(view()).await;
        assert!(row.text().contains("Save folder"));
        assert!(row.text().contains("Not set"));
        assert!(row.disabled("Copy the saves now"));
        assert!(row.disabled("Clear the save folder"));
    });
}

#[test]
fn shows_the_folder_and_its_last_copy_and_copies_now() {
    page_test(async {
        let mut row = Opened::row(PcSaveView {
            synced_at: Some("2026-11-20T10:00:00Z".to_string()),
            copy_machine: Some("DESK".to_string()),
            ..view_with_folder()
        })
        .await;
        assert!(row.text().contains(FOLDER));
        let copied = Regex::new("Last copied .*DESK").expect("a pattern");
        assert!(copied.is_match(&row.text()), "{}", row.text());
        row.api.sync_pc_saves.resolves(PcSaveView {
            synced_at: Some("2026-11-26T10:00:00Z".to_string()),
            ..view_with_folder()
        });
        row.click("Copy the saves now").await;
        assert_eq!(*row.api.sync_pc_saves.calls.lock(), [GAME_ID]);
    });
}

#[test]
fn offers_the_two_answers_of_a_conflict_and_of_another_pcs_copy() {
    page_test(async {
        let mut row = Opened::row(PcSaveView {
            conflict: Some(PcSaveViewConflict {
                local_at: "2026-11-20T10:00:00Z".to_string(),
                cloud_at: "2026-11-21T10:00:00Z".to_string(),
                cloud_device: "DESK".to_string(),
                gone: None,
            }),
            ..view_with_folder()
        })
        .await;
        assert!(row.text().contains("pick which to keep"));
        row.api
            .resolve_pc_save_conflict
            .resolves(view_with_folder());
        row.click("Keep the Emulation folder's copy").await;
        assert_eq!(
            *row.api.resolve_pc_save_conflict.calls.lock(),
            [(GAME_ID.to_string(), SaveConflictKeep::Cloud)]
        );

        let mut row = Opened::row(PcSaveView {
            confirm: Some(PcSaveViewConfirm {
                machine: "DESK".to_string(),
                title: "Hollow Knight".to_string(),
            }),
            ..view_with_folder()
        })
        .await;
        row.api.answer_pc_save_copy.resolves(view_with_folder());
        row.click("Use that copy").await;
        assert_eq!(
            *row.api.answer_pc_save_copy.calls.lock(),
            [(GAME_ID.to_string(), true)]
        );
    });
}

#[test]
fn choose_checks_the_folder_first_a_small_one_is_set_at_once_a_large_one_is_asked_about() {
    page_test(async {
        let mut row = Opened::row(view()).await;
        row.api.choose_folder.resolves(Some(FOLDER.to_string()));
        row.api.inspect_pc_save_folder.resolves(PcSaveFolderCheck {
            path: FOLDER.to_string(),
            bytes: 2048,
            files: 2,
            large: false,
        });
        row.api.set_pc_save_folder.resolves(view_with_folder());
        row.click("Choose the save folder").await;
        assert_eq!(
            row.folders_set(),
            [(GAME_ID.to_string(), Some(FOLDER.to_string()))]
        );

        row.api.set_pc_save_folder.clear();
        row.api.inspect_pc_save_folder.resolves(PcSaveFolderCheck {
            path: "C:\\Saves\\Big".to_string(),
            bytes: 150 * 1024 * 1024,
            files: 300,
            large: true,
        });
        row.click("Choose the save folder").await;
        assert!(row.folders_set().is_empty());
        let asked = row.page.run(|| {
            UI_STORE
                .get_state()
                .modals
                .last()
                .map(|open| open.modal.clone())
        });
        let Some(Modal::Confirm { on_confirm, .. }) = asked else {
            panic!("no confirm dialog");
        };
        row.page.run(|| on_confirm(false));
        row.page.settle().await;
        assert_eq!(
            row.folders_set(),
            [(GAME_ID.to_string(), Some("C:\\Saves\\Big".to_string()))]
        );
    });
}

#[test]
fn a_refused_folder_shows_mains_reason() {
    page_test(async {
        let mut row = Opened::row(view()).await;
        row.api.choose_folder.resolves(Some("C:\\".to_string()));
        row.api.inspect_pc_save_folder.rejects(
            "Error invoking remote method 'playout:inspectPcSaveFolder': Error: That folder is too broad.",
        );
        row.click("Choose the save folder").await;
        assert!(row.folders_set().is_empty());
        let toast = row
            .page
            .run(|| UI_STORE.get_state().toasts.last().cloned())
            .expect("a toast");
        assert_eq!(toast.text, "That folder is too broad.");
        assert_eq!(toast.kind, ToastKind::Error);
    });
}

#[test]
fn the_edit_sheet_has_the_save_folder_row_for_a_game_the_user_added_not_for_a_hosts_game() {
    page_test(async {
        let sheet = Opened::sheet(game_with(json!({}))).await;
        assert!(sheet.text().contains("Save folder"));
        let remote = json!({
            "hostId": "h",
            "hostName": "Desk",
            "hostGameId": GAME_ID,
            "streamable": true,
            "downloadable": false
        });
        let sheet = Opened::sheet(game_with(json!({ "remote": remote }))).await;
        // PORT-NOTE: not in the original: the sheet did open, so the row is missing for the right reason.
        assert!(sheet.button("Save").is_some());
        assert!(!sheet.text().contains("Save folder"));
    });
}
