//! Library cover size (settings.ui.libraryCoverScale): the cover-size slider in Settings > Library picks one of these
//! steps (the same for every Library tab). Each step stands for a number of covers per row, about 6 / step at a 16:9
//! screen (10, 9, 8, 7, 6, 5 and 4 columns); the covers then stretch or shrink so the row fills the width between the
//! grid's side insets exactly (library_layout). 1 is six covers per row and the default.

use serde::{Deserialize, Serialize};

pub const COVER_SCALE_STEPS: [f64; 7] = [0.6, 0.67, 0.75, 0.86, 1.0, 1.2, 1.5];

pub const DEFAULT_COVER_SCALE: f64 = 1.0;
pub const MIN_COVER_SCALE: f64 = COVER_SCALE_STEPS[0];
pub const MAX_COVER_SCALE: f64 = COVER_SCALE_STEPS[COVER_SCALE_STEPS.len() - 1];

/// A cover's original size, in units of --u (one 1080p canvas pixel).
pub const COVER_WIDTH_U: f64 = 240.0;
pub const COVER_HEIGHT_U: f64 = 360.0;

/// No cover is drawn narrower than this many --u, however many columns a step asks for.
const MIN_CARD_WIDTH_U: f64 = 96.0;
/// Nor wider than this many --u (675u tall, well inside the screen's height), however few columns.
const MAX_CARD_WIDTH_U: f64 = 450.0;

/// The index of the default step (1) in COVER_SCALE_STEPS.
fn default_index() -> usize {
    COVER_SCALE_STEPS
        .iter()
        .position(|step| *step == DEFAULT_COVER_SCALE)
        .unwrap_or(0)
}

/// JS `Math.round`: halves go up (towards +infinity).
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// The index of the step nearest `scale` (a non-number or NaN = the default's).
///
/// PORT-NOTE: the original takes `unknown`; here "not a number" is `None` (or NaN / an infinity), so both
/// `cover_scale_index(0.9)` and `cover_scale_index(None)` work.
pub fn cover_scale_index(scale: impl Into<Option<f64>>) -> usize {
    let scale = match scale.into() {
        Some(scale) if scale.is_finite() => scale,
        _ => return default_index(),
    };
    let mut best = 0;
    for i in 1..COVER_SCALE_STEPS.len() {
        if (COVER_SCALE_STEPS[i] - scale).abs() < (COVER_SCALE_STEPS[best] - scale).abs() {
            best = i;
        }
    }
    best
}

/// The step nearest `scale` (clamped to the ends; a non-number = the default).
pub fn nearest_cover_scale(scale: impl Into<Option<f64>>) -> f64 {
    COVER_SCALE_STEPS[cover_scale_index(scale)]
}

/// One step bigger (`delta` 1) or smaller (-1), staying at the ends.
pub fn step_cover_scale(scale: f64, delta: i32) -> f64 {
    let last = COVER_SCALE_STEPS.len() as i64 - 1;
    let index = (cover_scale_index(scale) as i64 + i64::from(delta.signum())).clamp(0, last);
    COVER_SCALE_STEPS[index as usize]
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryLayoutInput {
    /// The width the columns fill, in px: the grid viewport minus its side insets. 0 or less = not measured yet.
    pub width: f64,
    /// One --u in px.
    pub unit: f64,
    /// The gap between columns, in px.
    pub gap: f64,
    /// The cover-size step (settings.ui.libraryCoverScale); other values count as their nearest step.
    pub scale: f64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryLayout {
    pub columns: u32,
    /// One cover's width and height, in px; the row of `columns` covers and their gaps is exactly `width` wide.
    pub card_width: f64,
    pub card_height: f64,
    /// cardWidth as a multiple of the original 240u width: what --library-cover-scale is set to.
    pub effective_scale: f64,
}

/// The covers per row of every step at `width` px. Today's size (step 1) fits as many 240u covers as the width holds,
/// rounded to the nearest; another step takes that count divided by the step. Counting outward from step 1, each
/// smaller step gets at least one cover more than the next bigger one and each bigger step at least one fewer than
/// the next smaller one, so the default stays at the plain fit on any window (narrow and portrait ones included).
/// Covers stay between 96u and 450u wide: the narrowest stays readable, the widest (675u tall) fits the screen's height.
pub fn step_columns(width: f64, unit: f64, gap: f64) -> Vec<u32> {
    let base = js_round((width + gap) / (COVER_WIDTH_U * unit + gap)).max(1.0);
    let most = base.max(((width + gap) / (MIN_CARD_WIDTH_U * unit + gap)).floor());
    let least = base.min(
        ((width + gap) / (MAX_CARD_WIDTH_U * unit + gap))
            .ceil()
            .max(1.0),
    );
    let middle = default_index();
    let mut columns: Vec<f64> = COVER_SCALE_STEPS
        .iter()
        .map(|step| js_round(base / step).max(1.0))
        .collect();
    columns[middle] = base;
    for i in (0..middle).rev() {
        columns[i] = columns[i].max(columns[i + 1] + 1.0);
    }
    for i in (middle + 1)..columns.len() {
        columns[i] = columns[i].min(columns[i - 1] - 1.0);
    }
    columns
        .into_iter()
        // `least` is 1 or more, so the count is a positive whole number (NaN, from a NaN input, becomes 0).
        .map(|c| least.max(most.min(c)) as u32)
        .collect()
}

/// The Library grid at a cover-size step: how many covers a row holds and how big they are drawn so the row fills
/// `width` exactly. Before the width is known (0), the step's covers per row at a 16:9 screen at the step's own size.
pub fn library_layout(input: LibraryLayoutInput) -> LibraryLayout {
    let LibraryLayoutInput {
        width,
        unit,
        gap,
        scale,
    } = input;
    let index = cover_scale_index(scale);
    let step = COVER_SCALE_STEPS[index];
    let u = if unit > 0.0 { unit } else { 1.0 };
    let g = gap.max(0.0);
    // `!(width > 0)`: a NaN width counts as not measured too.
    if !(width > 0.0) {
        let columns = js_round(6.0 / step).max(1.0) as u32;
        let card_width = COVER_WIDTH_U * u * step;
        return LibraryLayout {
            columns,
            card_width,
            card_height: card_width * 1.5,
            effective_scale: step,
        };
    }
    let columns = step_columns(width, u, g)[index];
    let count = f64::from(columns);
    let card_width = ((width - (count - 1.0) * g) / count).max(1.0);
    LibraryLayout {
        columns,
        card_width,
        card_height: (card_width * COVER_HEIGHT_U) / COVER_WIDTH_U,
        effective_scale: card_width / (COVER_WIDTH_U * u),
    }
}
