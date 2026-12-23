use std::collections::HashMap;

use playout_shared::types::{Game, LibraryScrollPosition};

use super::format::intl::js_round;

// A Library tab's scroll position (pure). Saved as the game at the start of the top visible row and how far the view
// was past that row's top, not as pixels: the window may have another width next time (other columns), and games may
// have been added or removed above, yet the same games are back at the top.

/// The grid's row geometry: card height plus the row gap, and the viewport's padding above the first row (px).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RowGeometry {
    pub row_stride: f64,
    pub padding_top: f64,
}

/// Where `scroll_top` is, as a saved position; None at the top (nothing to remember).
pub fn scroll_anchor(
    games: &[Game],
    columns: usize,
    geometry: &RowGeometry,
    scroll_top: f64,
) -> Option<LibraryScrollPosition> {
    let RowGeometry {
        row_stride,
        padding_top,
    } = *geometry;
    if scroll_top <= 1.0 || row_stride <= 0.0 || columns == 0 || games.is_empty() {
        return None;
    }
    let row = ((scroll_top - padding_top) / row_stride).floor().max(0.0) as usize;
    let game = &games[row.saturating_mul(columns).min(games.len() - 1)];
    let offset = (scroll_top - (padding_top + row as f64 * row_stride)).max(0.0);
    Some(LibraryScrollPosition {
        game_id: game.id.clone(),
        offset: js_round(offset),
    })
}

/// The scroll_top that shows `position` again: the row now holding its game, plus the offset (at most one row, in case
/// the cards got smaller). None when the game is no longer in the tab (the tab then opens as before).
pub fn scroll_top_for(
    position: &LibraryScrollPosition,
    index_of: &HashMap<String, usize>,
    columns: usize,
    geometry: &RowGeometry,
) -> Option<f64> {
    let index = *index_of.get(&position.game_id)?;
    if columns == 0 || geometry.row_stride <= 0.0 {
        return None;
    }
    let row = index / columns;
    Some(
        geometry.padding_top
            + row as f64 * geometry.row_stride
            + position.offset.min(geometry.row_stride),
    )
}

/// What [`visible_rows`] answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VisibleRows {
    pub first: usize,
    pub last: usize,
}

/// The rows wholly inside the viewport at `scroll_top` (first <= last; first may equal last when only one fits).
pub fn visible_rows(
    scroll_top: f64,
    viewport_height: f64,
    geometry: &RowGeometry,
    row_count: usize,
) -> VisibleRows {
    let RowGeometry {
        row_stride,
        padding_top,
    } = *geometry;
    if row_stride <= 0.0 || row_count == 0 {
        return VisibleRows { first: 0, last: 0 };
    }
    let last_row = (row_count - 1) as f64;
    let first = ((scroll_top - padding_top) / row_stride).ceil().max(0.0);
    // A row counts as visible when its card fits; the gap below the last card may be cut off.
    let last = ((scroll_top + viewport_height - padding_top) / row_stride).floor() - 1.0;
    let clamped_first = first.min(last_row);
    VisibleRows {
        first: clamped_first as usize,
        last: clamped_first.max(last.min(last_row)) as usize,
    }
}

/// The card to focus when a tab opens scrolled: its remembered card when that is on screen, else the first card of the
/// top visible row, so focusing it does not scroll the view away from where it was left.
pub fn focus_target_after_scroll(
    games: &[Game],
    columns: usize,
    remembered: Option<&str>,
    index_of: &HashMap<String, usize>,
    rows: VisibleRows,
) -> Option<String> {
    if games.is_empty() || columns == 0 {
        return None;
    }
    if let Some((id, index)) = remembered.and_then(|id| Some((id, *index_of.get(id)?))) {
        let row = index / columns;
        if row >= rows.first && row <= rows.last {
            return Some(id.to_string());
        }
    }
    games
        .get((rows.first * columns).min(games.len() - 1))
        .map(|game| game.id.clone())
}
