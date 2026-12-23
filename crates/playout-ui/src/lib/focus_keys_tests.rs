//! The port of focusKeys.test.ts.

use playout_shared::types::{
    InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource, InstallQueueEntryState,
};

use super::focus_keys::{
    add_games_tile_focus_key, card_focus_key, download_queue_all_key, download_queue_empty_key,
    download_queue_row_key, download_queue_safe_focus_key, parse_card_focus_key, row_focus_key,
    CardFocusKey,
};

fn card(row_id: &str, game_id: &str) -> Option<CardFocusKey> {
    Some(CardFocusKey {
        row_id: row_id.to_string(),
        game_id: game_id.to_string(),
    })
}

#[test]
fn builds_card_tile_and_row_keys() {
    assert_eq!(
        card_focus_key("recent", "steam:620"),
        "card:recent:steam:620"
    );
    assert_eq!(add_games_tile_focus_key("recent"), "card:recent:add-games");
    assert_eq!(row_focus_key("platform:steam"), "row:platform:steam");
}

#[test]
fn parses_card_keys_for_plain_and_platform_rows() {
    assert_eq!(
        parse_card_focus_key(Some("card:recent:steam:620")),
        card("recent", "steam:620")
    );
    assert_eq!(
        parse_card_focus_key(Some("card:platform:snes:rom:snes:abc")),
        card("platform:snes", "rom:snes:abc")
    );
    assert_eq!(
        parse_card_focus_key(Some("card:search:epic:fortnite")),
        card("search", "epic:fortnite")
    );
    assert_eq!(parse_card_focus_key(Some("row:recent")), None);
    assert_eq!(parse_card_focus_key(None), None);
    assert_eq!(parse_card_focus_key(Some("card:")), None);
}

fn entry(game_id: &str) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game_id.to_string(),
        title: game_id.to_string(),
        kind: InstallQueueEntryKind::ALL[0],
        source: InstallQueueEntrySource::ALL[0],
        from: String::new(),
        state: InstallQueueEntryState::ALL[0],
        added_at: String::new(),
        waiting_for: None,
        paused: None,
    }
}

#[test]
fn lands_on_the_first_rows_title_never_a_button_so_a_after_opening_stops_nothing() {
    assert_eq!(
        download_queue_row_key("quickpanel:downloads", "steam:620", "remove"),
        "quickpanel:downloads:steam:620:remove"
    );
    assert_eq!(
        download_queue_safe_focus_key("quickpanel:downloads", &[entry("a"), entry("b")]).as_deref(),
        Some("quickpanel:downloads:a:info")
    );
}

#[test]
fn is_undefined_for_an_empty_queue_the_opener_falls_back_to_its_own_default() {
    assert_eq!(
        download_queue_safe_focus_key("quickpanel:downloads", &[]),
        None
    );
    // The empty list's own focus stop never collides with a row key (game ids carry a source prefix).
    assert_eq!(
        download_queue_empty_key("overlay:downloads"),
        "overlay:downloads:empty"
    );
    assert_eq!(
        download_queue_all_key("overlay:downloads"),
        "overlay:downloads:pause-all"
    );
}
