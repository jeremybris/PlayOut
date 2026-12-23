//! The port of GameCard.test.tsx: the missing-cover placeholder's sign-in notice (only without a cover and without any
//! sign-in art source), and the download bar.

use std::cell::Cell;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, InstallProgress, InstallQueueEntry, Settings};
use serde_json::{json, Value};

use super::console_icon_tests::page::{page_test, El, Page};
use super::game_card::GameCard;
use crate::input::focus::init_focus;
use crate::state::install_queue::INSTALL_QUEUE_STORE;
use crate::state::installs::INSTALLS_STORE;
use crate::state::settings::SETTINGS_STORE;
use crate::state::streaming::STREAMING_STORE;
use crate::store::Shared;

fn game(patch: Value) -> Game {
    let mut game = json!({
        "id": "rom:snes:x",
        "source": "rom",
        "externalId": "snes/x.sfc",
        "platformId": "snes",
        "title": "Obscure Game",
        "sortTitle": "obscure game",
        "installed": true,
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": "D:/roms/x.sfc" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "addedAt": "2026-11-01T00:00:00.000Z",
        "playtimeMinutes": 0,
        "playCount": 0,
        "metadataStatus": "done",
        "metadata": {},
        "media": {},
        "user": {}
    });
    if let (Some(game), Value::Object(patch)) = (game.as_object_mut(), patch) {
        game.extend(patch);
    }
    serde_json::from_value(game).expect("a game")
}

fn host_info(host_name: &str) -> Value {
    json!({
        "hostId": "host",
        "hostName": host_name,
        "hostGameId": "1",
        "streamable": false,
        "downloadable": false
    })
}

/// The card's tree, with the stores set by `set_up` first.
fn render_with(
    game: Game,
    settings: Option<Settings>,
    progress_id: Option<&str>,
    set_up: impl FnOnce(),
) -> El {
    let progress_id = progress_id.map(str::to_string);
    let mut page = Page::new(move || {
        rsx! {
            GameCard { game: game.clone(), row_id: "test", progress_id: progress_id.clone() }
        }
    });
    let settings = Cell::new(settings);
    page.run(|| {
        init_focus();
        SETTINGS_STORE.set_state(|s| s.settings = settings.take().map(Shared::new));
        set_up();
    });
    page.render();
    page.host()
}

fn render(game: Game, settings: Option<Settings>) -> El {
    render_with(game, settings, None, || {})
}

fn no_keys() -> Settings {
    default_settings()
}

fn with_key() -> Settings {
    let mut settings = default_settings();
    settings.scrapers.steamgriddb.api_key = "fake-key".to_string();
    settings
}

fn notice(host: &El) -> Option<El> {
    host.first(|el| el.attr("data-testid") == Some("cover-sign-in"))
}

fn bar(host: &El) -> Option<El> {
    host.first(|el| el.attr("role") == Some("progressbar"))
}

#[test]
fn sign_in_notice_shows_on_a_coverless_card_when_no_art_source_is_set_up() {
    page_test(async {
        let host = render(game(json!({})), Some(no_keys()));
        let notice = notice(&host).expect("the notice");
        assert_eq!(notice.text(), "Sign in for covers · Settings › Metadata");
        assert_eq!(
            notice.attr("title"),
            Some("Sign in to SteamGridDB in Settings › Metadata to get this cover")
        );
        // The title stays on the placeholder.
        assert_eq!(
            host.class("card__placeholder-title").map(|el| el.text()),
            Some("Obscure Game".to_string())
        );
    });
}

#[test]
fn sign_in_notice_is_absent_when_an_art_source_is_set_up() {
    page_test(async {
        assert!(notice(&render(game(json!({})), Some(with_key()))).is_none());
    });
}

#[test]
fn sign_in_notice_is_absent_when_the_game_has_a_cover() {
    page_test(async {
        let covered = game(json!({ "media": { "cover": "media://cache/x/cover.jpg" } }));
        assert!(notice(&render(covered, Some(no_keys()))).is_none());
    });
}

#[test]
fn sign_in_notice_is_absent_for_a_paired_host_game_and_before_the_settings_load() {
    page_test(async {
        let remote = game(json!({ "remote": host_info("Host") }));
        assert!(notice(&render(remote, Some(no_keys()))).is_none());
        assert!(notice(&render(game(json!({})), None)).is_none());
    });
}

#[test]
fn download_bar_shows_a_paused_host_rom_download_with_its_percent_not_greyed() {
    page_test(async {
        let id = "remote:host:1";
        let card = game(json!({ "id": id, "installed": false, "remote": host_info("Den") }));
        let host = render_with(card, Some(with_key()), None, || {
            let progress = serde_json::from_value(json!({
                "gameId": id,
                "hostId": "host",
                "state": "paused",
                "bytesDone": 42,
                "bytesTotal": 100,
                "percent": 42
            }))
            .expect("a download");
            STREAMING_STORE.set_state(|s| {
                s.downloads = Shared::new(IndexMap::from([(id.to_string(), progress)]));
            });
        });
        let bar = bar(&host).expect("the bar");
        assert!(bar.has_class("card__progress--paused"));
        assert_eq!(bar.attr("aria-valuenow"), Some("42"));
        assert_eq!(bar.attr("aria-valuetext"), Some("Paused · 42%"));
        assert_eq!(
            host.class("card__progress-text").map(|el| el.text()),
            Some("42%".to_string())
        );
        assert!(host
            .class("card")
            .is_some_and(|card| card.has_class("card--downloading")));
    });
}

#[test]
fn download_bar_follows_another_copys_install() {
    page_test(async {
        let set_up = || {
            let progress: InstallProgress = serde_json::from_value(json!({
                "gameId": "epic:x",
                "source": "epic",
                "state": "downloading",
                "percent": 10,
                "startedAt": "2026-12-01T00:00:00.000Z",
                "updatedAt": "2026-12-01T00:00:00.000Z"
            }))
            .expect("an install");
            INSTALLS_STORE.set_state(|s| {
                s.installs = Shared::new(IndexMap::from([("epic:x".to_string(), progress)]));
            });
        };
        let card = game(json!({ "id": "steam:x", "installed": false }));
        assert!(bar(&render_with(card.clone(), Some(with_key()), None, set_up)).is_none());
        let host = render_with(card, Some(with_key()), Some("epic:x"), set_up);
        assert_eq!(
            bar(&host).expect("the bar").attr("aria-valuenow"),
            Some("10")
        );
    });
}

#[test]
fn download_bar_is_not_drawn_for_a_game_only_waiting_in_the_queue() {
    page_test(async {
        let entries: Vec<InstallQueueEntry> = serde_json::from_value(json!([
            {
                "gameId": "other",
                "title": "Other",
                "kind": "store",
                "source": "steam",
                "from": "Steam",
                "state": "active",
                "addedAt": "2026-12-01T00:00:00.000Z"
            },
            {
                "gameId": "steam:w",
                "title": "Waiting",
                "kind": "store",
                "source": "steam",
                "from": "Steam",
                "state": "waiting",
                "addedAt": "2026-12-01T00:00:00.000Z"
            }
        ]))
        .expect("a queue");
        let card = game(json!({ "id": "steam:w", "installed": false }));
        let host = render_with(card, Some(with_key()), None, move || {
            INSTALL_QUEUE_STORE.set_state(|s| s.entries = Shared::new(entries));
        });
        assert!(bar(&host).is_none());
        // Its marker shows the place.
        assert_eq!(
            host.class("card__marker--queued").map(|el| el.text()),
            Some("1".to_string())
        );
        assert!(!host
            .class("card")
            .expect("the card")
            .has_class("card--downloading"));
    });
}
