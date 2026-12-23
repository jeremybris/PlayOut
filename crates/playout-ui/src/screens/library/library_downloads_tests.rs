//! With the playable-first button on, a game being downloaded (and the waiting install queue) leads the Library's
//! grid; a progress tick does not re-sort it. The port of Library.downloads.test.tsx.

use std::cell::RefCell;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::types::{
    Game, InstallProgress, InstallQueueEntry, LibrarySortId, RemoteLibrary, RomDownloadProgress,
};
use serde_json::{json, Value};

use super::library_power_tests::library_page::LibraryPage;
use super::tab_strip_tests::page::{page_test, Calls, El, Layout, Page};
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx;
use crate::lib::library_tabs::{new_tab_def, NewTabDefOptions};
use crate::state::downloads::use_downloading_key;
use crate::state::install_queue::INSTALL_QUEUE_STORE;
use crate::state::installs::INSTALLS_STORE;
use crate::state::library::LIBRARY_STORE;
use crate::state::library_tabs::activate_tab;
use crate::state::streaming::STREAMING_STORE;
use crate::store::Shared;
use crate::window_local::WindowLocal;

const TIME: &str = "2026-12-01T00:00:00.000Z";

/// `{ ...base, ...over }`, read as a `T`.
fn made<T: serde::de::DeserializeOwned>(mut base: Value, over: Value) -> T {
    for (key, value) in over.as_object().into_iter().flatten() {
        base[key.as_str()] = value.clone();
    }
    serde_json::from_value(base).expect("a valid value")
}

fn game_with(id: &str, title: &str, installed: bool, over: Value) -> Game {
    let base = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": installed,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {},
    });
    made(base, over)
}

fn game(id: &str, title: &str, installed: bool) -> Game {
    game_with(id, title, installed, json!({}))
}

fn queued_with(game_id: &str, state: &str, over: Value) -> InstallQueueEntry {
    let base = json!({
        "gameId": game_id,
        "title": game_id,
        "kind": "store",
        "source": "steam",
        "from": "Steam",
        "state": state,
        "addedAt": TIME,
    });
    made(base, over)
}

fn queued(game_id: &str, state: &str) -> InstallQueueEntry {
    queued_with(game_id, state, json!({}))
}

fn set_queue(entries: Vec<InstallQueueEntry>) {
    INSTALL_QUEUE_STORE.set_state(|s| s.entries = Shared::new(entries));
}

/// One store install, downloading.
fn set_install(game_id: &str, source: &str, percent: f64) {
    let progress: InstallProgress = serde_json::from_value(json!({
        "gameId": game_id,
        "source": source,
        "state": "downloading",
        "percent": percent,
        "startedAt": TIME,
        "updatedAt": TIME,
    }))
    .expect("an install");
    INSTALLS_STORE.set_state(|s| {
        s.installs = Shared::new(IndexMap::from([(game_id.to_string(), progress)]));
    });
}

/// One ROM download from another PC, of 100 bytes.
fn set_rom(game_id: &str, host_id: &str, state: &str, bytes_done: i64) {
    let progress: RomDownloadProgress = serde_json::from_value(json!({
        "gameId": game_id,
        "hostId": host_id,
        "state": state,
        "bytesDone": bytes_done,
        "bytesTotal": 100,
        "percent": bytes_done,
    }))
    .expect("a download");
    STREAMING_STORE.set_state(|s| {
        s.downloads = Shared::new(IndexMap::from([(game_id.to_string(), progress)]));
    });
}

fn set_games(games: Vec<Game>) {
    LIBRARY_STORE.set_state(|s| {
        s.by_id = Shared::new(games.iter().map(|g| (g.id.clone(), g.clone())).collect());
        s.games = Shared::new(games);
    });
}

/// The Library with `games`: tab "a" with playable first on, tab "b" with it off, both by title.
async fn page_with(games: Vec<Game>) -> LibraryPage {
    let tab = |id: &str, playable_first: Option<bool>| {
        let options = NewTabDefOptions {
            sort: Some(LibrarySortId::TitleAsc),
            playable_first,
            ..Default::default()
        };
        new_tab_def(options, Some(id))
    };
    let page = LibraryPage::new(&[tab("a", None), tab("b", Some(false))]).await;
    page.run(|| {
        set_games(games);
        set_queue(Vec::new());
        INSTALLS_STORE.set_state(|s| s.installs = Shared::default());
    });
    page
}

async fn page() -> LibraryPage {
    page_with(vec![
        game("steam:a", "Alpha", true),
        game("steam:b", "Beta", false),
        game("steam:c", "Celeste", true),
        game("steam:d", "Doom", false),
        game("steam:e", "Echo", false),
    ])
    .await
}

const PROGRESS_BAR: &str = "[role=\"progressbar\"]";

impl LibraryPage {
    /// The cards with a game, in the grid's order.
    fn cards(&self) -> Vec<El> {
        let host = self.host();
        let cards = host.all(".card").into_iter();
        cards
            .filter(|card| card.attr("data-game-id").is_some())
            .cloned()
            .collect()
    }

    fn order(&self) -> Vec<String> {
        let ids = self.cards().into_iter();
        ids.filter_map(|card| card.attr("data-game-id").map(str::to_string))
            .collect()
    }

    fn card(&self, id: &str) -> El {
        let mut cards = self.cards().into_iter();
        cards
            .find(|card| card.attr("data-game-id") == Some(id))
            .expect("the card")
    }

    /// `act(() => ..)`, then settle.
    async fn act(&mut self, change: impl FnOnce()) {
        self.run(change);
        self.settle().await;
    }
}

// ---- downloads at the top of the Library -------------------------------------------------------------------------

#[test]
fn moves_the_active_download_first_then_the_waiting_queue_in_its_order_with_a_bar_on_the_active_one(
) {
    page_test(async {
        let mut page = page().await;
        page.render().await;
        assert_eq!(
            page.order(),
            ["steam:a", "steam:c", "steam:b", "steam:d", "steam:e"]
        );
        page.act(|| {
            set_queue(vec![
                queued("steam:e", "active"),
                queued("steam:d", "waiting"),
                queued("steam:b", "waiting"),
            ]);
        })
        .await;
        assert_eq!(
            page.order(),
            ["steam:e", "steam:d", "steam:b", "steam:a", "steam:c"]
        );
        let cards = page.cards();
        assert!(cards[0].first(PROGRESS_BAR).is_some());
        assert!(cards[1].first(PROGRESS_BAR).is_none());
        assert!(cards[1].first(".card__marker--queued").is_some());
        // The queue's order changes: so does the list's.
        page.act(|| {
            set_queue(vec![
                queued("steam:e", "active"),
                queued("steam:b", "waiting"),
                queued("steam:d", "waiting"),
            ]);
        })
        .await;
        assert_eq!(
            page.order(),
            ["steam:e", "steam:b", "steam:d", "steam:a", "steam:c"]
        );
    });
}

#[test]
fn moves_a_grouped_card_for_another_copys_download_its_bar_then_its_queue_place_follow_that_copy() {
    page_test(async {
        // Odyssey on Steam (shown) and Epic, grouped into one card; neither installed.
        let mut page = page_with(vec![
            game("steam:a", "Alpha", true),
            game("steam:b", "Beta", false),
            game("steam:o", "Odyssey", false),
            game_with("epic:o", "Odyssey", false, json!({ "source": "epic" })),
            game("steam:e", "Echo", false),
        ])
        .await;
        page.render().await;
        assert_eq!(page.order(), ["steam:a", "steam:b", "steam:e", "steam:o"]);

        // The Epic copy waits behind another download: the Steam card follows it, with its queue place.
        page.act(|| {
            set_queue(vec![
                queued("steam:e", "active"),
                queued_with(
                    "epic:o",
                    "waiting",
                    json!({ "source": "epic", "from": "Epic Games" }),
                ),
            ]);
        })
        .await;
        assert_eq!(page.order(), ["steam:e", "steam:o", "steam:a", "steam:b"]);
        let odyssey = page.card("steam:o");
        assert!(odyssey.first(PROGRESS_BAR).is_none());
        let marker = odyssey.first(".card__marker--queued").expect("the marker");
        assert_eq!(marker.text(), "1");

        // Paused while it waits: the marker says so.
        page.act(|| {
            set_queue(vec![
                queued("steam:e", "active"),
                queued_with(
                    "epic:o",
                    "waiting",
                    json!({ "source": "epic", "from": "Epic Games", "paused": true }),
                ),
            ]);
        })
        .await;
        let odyssey = page.card("steam:o");
        let marker = odyssey.first(".card__marker--queued").expect("the marker");
        let label = marker.attr("aria-label").expect("its name");
        assert!(label.to_lowercase().contains("paused"), "{label}");

        // Its turn: the Epic install runs, and the Steam card shows its bar first in the list.
        page.act(|| {
            set_queue(vec![queued_with(
                "epic:o",
                "active",
                json!({ "source": "epic", "from": "Epic Games" }),
            )]);
            set_install("epic:o", "epic", 37.0);
        })
        .await;
        assert_eq!(page.order()[0], "steam:o");
        let odyssey = page.card("steam:o");
        let bar = odyssey.first(PROGRESS_BAR).expect("the bar");
        assert_eq!(bar.attr("aria-valuenow"), Some("37"));
        assert!(odyssey.first(".card__marker--queued").is_none());
    });
}

#[test]
fn puts_a_host_rom_paused_part_way_at_the_top_with_its_paused_bar() {
    page_test(async {
        let id = "remote:host:rom:snes:x";
        let remote_game = game_with(
            id,
            "Zelda",
            false,
            json!({
                "source": "rom",
                "platformId": "snes",
                "remote": {
                    "hostId": "host",
                    "hostName": "Den",
                    "hostGameId": "rom:snes:x",
                    "streamable": true,
                    "downloadable": true,
                },
            }),
        );
        let mut page = page().await;
        page.run(|| {
            STREAMING_STORE.set_state(|s| {
                s.remote = Some(Shared::new(RemoteLibrary {
                    games: vec![remote_game],
                    updated_at: TIME.to_string(),
                    ..Default::default()
                }));
            });
        });
        page.render().await;
        assert_eq!(page.order().last().map(String::as_str), Some(id));
        page.act(|| {
            set_rom(id, "host", "paused", 30);
            set_queue(vec![queued_with(
                id,
                "waiting",
                json!({
                    "title": "Zelda",
                    "kind": "host-rom",
                    "source": "host",
                    "from": "Den",
                    "paused": true,
                }),
            )]);
        })
        .await;
        assert_eq!(page.order()[0], id);
        let card = page.card(id);
        let bar = card.first(PROGRESS_BAR).expect("the bar");
        assert!(bar.has_class("card__progress--paused"));
        assert_eq!(bar.attr("aria-valuenow"), Some("30"));
    });
}

#[test]
fn keeps_the_plain_order_with_playable_first_off() {
    page_test(async {
        let mut page = page().await;
        page.act(|| {
            activate_tab("b");
            set_queue(vec![queued("steam:e", "active")]);
        })
        .await;
        page.render().await;
        assert_eq!(
            page.order(),
            ["steam:a", "steam:b", "steam:c", "steam:d", "steam:e"]
        );
    });
}

// ---- use_downloading_key -----------------------------------------------------------------------------------------

/// What the hook gave, render by render.
static KEYS: Calls<String> = WindowLocal::new(|| RefCell::new(Vec::new()));

#[allow(non_snake_case)]
fn Probe() -> Element {
    let key = use_downloading_key();
    KEYS.with_mut(|keys| keys.push(key));
    rsx! {}
}

struct ProbePage(Page);

impl ProbePage {
    async fn mount() -> Self {
        let mut page = Page::new(Probe, |_: &El, _: &El| Layout::default());
        page.run(|| {
            api_ctx::provide_api(create_mock_api(MockOptions {
                search: Some(String::new()),
            }));
        });
        page.render().await;
        Self(page)
    }

    async fn act(&mut self, change: impl FnOnce()) {
        self.0.run(change);
        self.0.settle().await;
    }

    fn keys(&self) -> Vec<String> {
        self.0.run(|| KEYS.cloned())
    }

    #[track_caller]
    fn assert_last(&self, key: &str) {
        assert_eq!(self.keys().last().map(String::as_str), Some(key));
    }
}

#[test]
fn downloading_key_changes_when_a_download_starts_or_the_queue_changes_not_on_a_progress_tick() {
    page_test(async {
        let mut probe = ProbePage::mount().await;
        probe.act(|| set_install("steam:e", "steam", 10.0)).await;
        let renders = probe.keys().len();
        probe.act(|| set_install("steam:e", "steam", 11.0)).await;
        probe.act(|| set_install("steam:e", "steam", 12.0)).await;
        assert_eq!(probe.keys().len(), renders);
        probe.assert_last("steam:e");
        probe
            .act(|| set_queue(vec![queued("steam:d", "waiting")]))
            .await;
        probe.assert_last("steam:e\nsteam:d");
        assert_eq!(probe.keys()[0], "");
    });
}

#[test]
fn downloading_key_lists_a_host_rom_download_paused_part_way_too_not_one_paused_before_its_first_bytes(
) {
    page_test(async {
        let mut probe = ProbePage::mount().await;
        let rom = "remote:h:r";
        probe.act(|| set_rom(rom, "h", "paused", 0)).await;
        probe.assert_last("");
        probe.act(|| set_rom(rom, "h", "downloading", 5)).await;
        probe.assert_last(rom);
        let renders = probe.keys().len();
        probe.act(|| set_rom(rom, "h", "downloading", 6)).await;
        assert_eq!(probe.keys().len(), renders);
        probe.act(|| set_rom(rom, "h", "paused", 6)).await;
        probe.assert_last(rom);
    });
}
