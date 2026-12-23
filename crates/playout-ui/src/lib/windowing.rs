//! Horizontal row windowing (design 6.9: rows render only the cards near the viewport). Pure index maths so
//! WindowedCards can be unit tested without a DOM. The port of lib/windowing.ts.

/// A run of mounted card indices, `end` exclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Segment {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CardWindowInput {
    /// Number of cards in the row.
    pub count: usize,
    /// The track's scrollLeft in px.
    pub scroll_left: f64,
    /// The track's clientWidth in px.
    pub client_width: f64,
    /// The track's left padding (page inset) before the first card, in px.
    pub padding_left: f64,
    /// Card width plus the flex gap, in px (0 when nothing could be measured yet).
    pub stride: f64,
    /// Cards rendered beyond each edge of the visible range, and around each pinned card.
    pub overscan: usize,
    /// Indices that must stay mounted whatever is visible (the focused / remembered card); out-of-range values are
    /// ignored.
    ///
    /// PORT-NOTE: the TS also ignored negative and fractional numbers here; `usize` cannot hold them, so a caller
    /// with a "none" index (-1) leaves it out of the list.
    pub pinned: Vec<usize>,
}

/// The runs of cards to mount: the visible range widened by `overscan` on both sides, plus `overscan` cards around
/// every pinned index (so a D-pad step from the focused card always has a mounted neighbour), merged and sorted.
/// Everything between runs is replaced by a spacer of the exact omitted width.
pub fn card_window(input: &CardWindowInput) -> Vec<Segment> {
    let CardWindowInput {
        count, overscan, ..
    } = *input;
    if count == 0 {
        return Vec::new();
    }
    let mut runs: Vec<Segment> = Vec::new();
    let mut add = |first: usize, last: usize| {
        let start = first.saturating_sub(overscan);
        let end = count.min(last.saturating_add(overscan).saturating_add(1));
        if end > start {
            runs.push(Segment { start, end });
        }
    };
    if input.stride > 0.0 {
        let offset = (input.scroll_left - input.padding_left).max(0.0);
        // The offsets are never negative, so the cast is Math.floor (and saturates far past the end).
        let index_at = |x: f64| (count - 1).min((x / input.stride) as usize);
        add(
            index_at(offset),
            index_at(offset + input.client_width.max(0.0)),
        );
    } else {
        // Nothing measured yet (first render): the start of the row.
        add(0, overscan);
    }
    for &index in &input.pinned {
        if index < count {
            add(index, index);
        }
    }
    merge_segments(&runs)
}

/// Sort and merge overlapping or touching runs.
pub fn merge_segments(runs: &[Segment]) -> Vec<Segment> {
    let mut sorted = runs.to_vec();
    sorted.sort_by_key(|run| run.start);
    let mut out: Vec<Segment> = Vec::new();
    for run in sorted {
        match out.last_mut() {
            Some(last) if run.start <= last.end => last.end = last.end.max(run.end),
            _ => out.push(run),
        }
    }
    out
}

pub fn same_segments(a: &[Segment], b: &[Segment]) -> bool {
    a == b
}

/// One child of a row-windowed grid: a spacer standing in for `rows` omitted rows, or one mounted row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLayoutEntry {
    Spacer { row: usize, rows: usize },
    Row { row: usize },
}

impl RowLayoutEntry {
    /// The row it starts at (`entry.row`, which both kinds have).
    pub fn row(&self) -> usize {
        match *self {
            RowLayoutEntry::Spacer { row, .. } | RowLayoutEntry::Row { row } => row,
        }
    }
}

/// The mounted rows and spacers of a row-windowed grid, in order: `segments` (sorted, non-overlapping, clamped to
/// `row_count`) become mounted rows and every gap before, between and after them a spacer of the exact number of
/// omitted rows, so the entries always account for all `row_count` rows.
pub fn grid_row_layout(segments: &[Segment], row_count: usize) -> Vec<RowLayoutEntry> {
    let mut out: Vec<RowLayoutEntry> = Vec::new();
    let mut cursor = 0;
    for segment in segments {
        let start = segment.start.min(row_count);
        let end = segment.end.min(row_count);
        if start > cursor {
            out.push(RowLayoutEntry::Spacer {
                row: cursor,
                rows: start - cursor,
            });
        }
        out.extend((start.max(cursor)..end).map(|row| RowLayoutEntry::Row { row }));
        cursor = cursor.max(end);
    }
    if cursor < row_count {
        out.push(RowLayoutEntry::Spacer {
            row: cursor,
            rows: row_count - cursor,
        });
    }
    out
}
