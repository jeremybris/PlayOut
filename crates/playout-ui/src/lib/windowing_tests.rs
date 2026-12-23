//! The port of windowing.test.ts.

use std::collections::HashMap;

use super::windowing::{
    card_window, grid_row_layout, merge_segments, same_segments, CardWindowInput, RowLayoutEntry,
    Segment,
};

/// 1080p reference: 240u card + 30u gap = 270 px stride, 88 px page inset, 1920 px wide track.
fn base() -> CardWindowInput {
    CardWindowInput {
        count: 500,
        scroll_left: 0.0,
        client_width: 1920.0,
        padding_left: 88.0,
        stride: 270.0,
        overscan: 6,
        pinned: Vec::new(),
    }
}

fn seg(start: usize, end: usize) -> Segment {
    Segment { start, end }
}

// cardWindow

#[test]
fn mounts_the_visible_cards_plus_the_overscan_on_both_sides() {
    // 1920 px of track shows cards 0..7 (card 7 starts at 88 + 7*270 = 1978 > 1920, so index 6 is the last
    // one fully or partly visible after the padding is removed: (1920)/270 = 7.1 -> 7).
    assert_eq!(card_window(&base()), [seg(0, 14)]);
    // Scrolled to card 100: visible 100..107, mounted 94..113.
    assert_eq!(
        card_window(&CardWindowInput {
            scroll_left: 88.0 + 100.0 * 270.0,
            ..base()
        }),
        [seg(94, 114)]
    );
}

#[test]
fn clamps_at_the_end_of_the_row() {
    assert_eq!(
        card_window(&CardWindowInput {
            scroll_left: 88.0 + 496.0 * 270.0,
            ..base()
        }),
        [seg(490, 500)]
    );
    assert_eq!(
        card_window(&CardWindowInput { count: 5, ..base() }),
        [seg(0, 5)]
    );
    assert_eq!(card_window(&CardWindowInput { count: 0, ..base() }), []);
}

#[test]
fn keeps_pinned_cards_mounted_with_their_neighbours_as_a_separate_island_when_far_away() {
    let pinned = |pinned: Vec<usize>| card_window(&CardWindowInput { pinned, ..base() });
    assert_eq!(pinned(vec![300]), [seg(0, 14), seg(294, 307)]);
    // A pinned card near the window merges into it.
    assert_eq!(pinned(vec![16]), [seg(0, 23)]);
    // Out-of-range or stale pins are ignored. (The -1 and 2.5 of the TS test cannot be written as a `usize`.)
    assert_eq!(pinned(vec![500, usize::MAX]), [seg(0, 14)]);
}

#[test]
fn falls_back_to_the_start_of_the_row_before_anything_could_be_measured() {
    assert_eq!(
        card_window(&CardWindowInput {
            stride: 0.0,
            client_width: 0.0,
            ..base()
        }),
        [seg(0, 13)]
    );
}

// mergeSegments / sameSegments

#[test]
fn merges_overlapping_and_touching_runs_in_order() {
    assert_eq!(
        merge_segments(&[seg(10, 20), seg(0, 5), seg(5, 8), seg(18, 25)]),
        [seg(0, 8), seg(10, 25)]
    );
}

#[test]
fn compares_runs_by_value() {
    assert!(same_segments(&[seg(0, 3)], &[seg(0, 3)]));
    assert!(!same_segments(&[seg(0, 3)], &[seg(0, 4)]));
    assert!(!same_segments(&[], &[seg(0, 1)]));
}

// gridRowLayout

// The Library grid's tracks: a spacer spans `rows` implicit card-height tracks, so with the row gap
// between tracks every entry's offset is its row times the stride (card height + gap).
const CARD_H: usize = 360;
const GAP: usize = 36;

/// The rows an entry stands for.
fn tracks(entry: &RowLayoutEntry) -> usize {
    match entry {
        RowLayoutEntry::Spacer { rows, .. } => *rows,
        RowLayoutEntry::Row { .. } => 1,
    }
}

fn offsets(entries: &[RowLayoutEntry]) -> HashMap<usize, usize> {
    let mut out = HashMap::new();
    let mut y = 0;
    for entry in entries {
        out.insert(entry.row(), y);
        y += tracks(entry) * CARD_H + tracks(entry) * GAP;
    }
    out
}

#[test]
fn accounts_for_every_row_with_spacers_before_between_and_after_the_mounted_segments() {
    let entries = grid_row_layout(&[seg(0, 4), seg(500, 503)], 1000);
    let (spacers, rows): (Vec<RowLayoutEntry>, Vec<RowLayoutEntry>) = entries
        .iter()
        .copied()
        .partition(|e| matches!(e, RowLayoutEntry::Spacer { .. }));
    assert_eq!(
        spacers,
        [
            RowLayoutEntry::Spacer { row: 4, rows: 496 },
            RowLayoutEntry::Spacer {
                row: 503,
                rows: 497
            },
        ]
    );
    assert_eq!(
        rows.iter().map(RowLayoutEntry::row).collect::<Vec<_>>(),
        [0, 1, 2, 3, 500, 501, 502]
    );
    assert_eq!(entries.iter().map(tracks).sum::<usize>(), 1000);
    // The pinned row far down the grid sits exactly where a fully mounted grid would put it.
    assert_eq!(offsets(&entries).get(&500), Some(&(500 * (CARD_H + GAP))));
}

#[test]
fn clamps_segments_to_the_row_count_and_needs_no_spacer_when_everything_is_mounted() {
    assert_eq!(
        grid_row_layout(&[seg(0, 10)], 4),
        [
            RowLayoutEntry::Row { row: 0 },
            RowLayoutEntry::Row { row: 1 },
            RowLayoutEntry::Row { row: 2 },
            RowLayoutEntry::Row { row: 3 },
        ]
    );
    assert_eq!(grid_row_layout(&[], 0), []);
    assert_eq!(
        grid_row_layout(&[], 3),
        [RowLayoutEntry::Spacer { row: 0, rows: 3 }]
    );
}
