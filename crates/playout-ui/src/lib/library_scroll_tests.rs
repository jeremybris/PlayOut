use std::collections::HashMap;

use playout_shared::types::{Game, LibraryScrollPosition};
use serde_json::json;

use super::library_scroll::*;

const GEOMETRY: RowGeometry = RowGeometry {
    row_stride: 300.0,
    padding_top: 20.0,
};

fn games() -> Vec<Game> {
    (0..30)
        .map(|i| {
            serde_json::from_value(json!({
                "id": format!("g{i}"),
                "source": "steam",
                "externalId": format!("g{i}"),
                "platformId": "steam",
                "title": "Game",
                "sortTitle": "game",
                "installed": true,
                "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
                "tracking": { "mode": "none" },
                "hidden": false,
                "favorite": false,
                "playtimeMinutes": 0,
                "playCount": 0,
                "addedAt": "2026-01-01T00:00:00.000Z",
                "metadata": {},
                "media": {},
                "metadataStatus": "none",
                "user": {}
            }))
            .expect("a game")
        })
        .collect()
}

fn index_of() -> HashMap<String, usize> {
    (0..30).map(|i| (format!("g{i}"), i)).collect()
}

fn position(game_id: &str, offset: f64) -> LibraryScrollPosition {
    LibraryScrollPosition {
        game_id: game_id.to_string(),
        offset,
    }
}

#[test]
fn saves_the_top_row_as_its_first_game_and_the_offset_past_it() {
    let games = games();
    assert_eq!(scroll_anchor(&games, 6, &GEOMETRY, 0.0), None);
    // Row 2 starts at 20 + 600 = 620; 700 is 80 px past it.
    assert_eq!(
        scroll_anchor(&games, 6, &GEOMETRY, 700.0),
        Some(position("g12", 80.0))
    );
    assert_eq!(scroll_anchor(&[], 6, &GEOMETRY, 700.0), None);
}

#[test]
fn puts_the_same_games_back_at_the_top_with_other_columns() {
    let index_of = index_of();
    let saved = scroll_anchor(&games(), 6, &GEOMETRY, 700.0).expect("a position");
    // Six columns: back to 700.
    assert_eq!(scroll_top_for(&saved, &index_of, 6, &GEOMETRY), Some(700.0));
    // Four columns (a narrower window): g12 is in row 3.
    assert_eq!(
        scroll_top_for(&saved, &index_of, 4, &GEOMETRY),
        Some(20.0 + 900.0 + 80.0)
    );
    assert_eq!(
        scroll_top_for(&position("gone", 0.0), &index_of, 6, &GEOMETRY),
        None
    );
    // An offset larger than a row (smaller cards now) is capped at one row.
    assert_eq!(
        scroll_top_for(&position("g0", 5000.0), &index_of, 6, &GEOMETRY),
        Some(320.0)
    );
}

#[test]
fn leaves_out_a_row_inside_the_scroll_padding_focusing_it_would_move_the_view() {
    // Saved offset 0: row 2's top is at the viewport's top edge, inside a 48 px scroll padding.
    let top = 620.0;
    assert_eq!(visible_rows(top, 800.0, &GEOMETRY, 5).first, 2);
    assert_eq!(
        visible_rows(top + 48.0, 800.0 - 96.0, &GEOMETRY, 5).first,
        3
    );
}

#[test]
fn focuses_the_remembered_card_when_it_is_on_screen_else_the_top_row() {
    let (games, index_of) = (games(), index_of());
    let rows = visible_rows(700.0, 800.0, &GEOMETRY, 5);
    assert_eq!(rows, VisibleRows { first: 3, last: 3 });
    let target = |remembered: Option<&str>, rows: VisibleRows| {
        focus_target_after_scroll(&games, 6, remembered, &index_of, rows)
    };
    assert_eq!(target(Some("g20"), rows).as_deref(), Some("g20"));
    assert_eq!(target(Some("g2"), rows).as_deref(), Some("g18"));
    assert_eq!(
        target(None, VisibleRows { first: 0, last: 1 }).as_deref(),
        Some("g0")
    );
}
