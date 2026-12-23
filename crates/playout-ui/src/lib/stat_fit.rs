//! Which of a row's stats are left out when the row is too narrow. The port of lib/statFit.ts.

/// One child of a row of stats: its natural width and, for one that may be left out, its drop rank.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FitItem {
    pub width: f64,
    /// Left out when the row is too narrow: rank 1 goes first; items of one rank go together. `None`: always kept.
    pub drop: Option<u32>,
}

/// The drop ranks of a row, lowest first, each once.
fn ranks_of(items: &[FitItem]) -> Vec<u32> {
    let mut ranks: Vec<u32> = items.iter().filter_map(|i| i.drop).collect();
    ranks.sort_unstable();
    ranks.dedup();
    ranks
}

/// Whether the items above rank `up_to`, `gap` apart, fit in `available` pixels.
fn fits(items: &[FitItem], gap: f64, up_to: u32, available: f64) -> bool {
    let mut kept = 0usize;
    let mut width = 0.0;
    for item in items {
        if item.drop.is_none_or(|rank| rank > up_to) {
            kept += 1;
            width += item.width;
        }
    }
    width + gap * kept.saturating_sub(1) as f64 <= available + 0.5
}

/// The drop rank at or below which a row leaves its items out so the rest, `gap` apart, fit in `available` pixels: 0
/// when everything fits, the highest rank when even that does not. Half a pixel of slack absorbs sub-pixel rounding.
pub fn drop_up_to(items: &[FitItem], gap: f64, available: f64) -> u32 {
    let ranks = ranks_of(items);
    std::iter::once(0)
        .chain(ranks.iter().copied())
        .find(|up_to| fits(items, gap, *up_to, available))
        .unwrap_or_else(|| ranks.last().copied().unwrap_or(0))
}

/// A row's children measured one way (as they are, or with the row's compact styles).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FitMeasure {
    pub items: Vec<FitItem>,
    pub gap: f64,
}

/// How a row is shown: the drop rank at or below which children are left out, and whether it is compact.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FitPlan {
    pub up_to: u32,
    pub compact: bool,
}

/// How a row fits in `available` pixels, from its widths as it is (`normal`) and with its compact styles (`compact`:
/// tighter gaps, shorter labels and values, `fit-compact`): everything as it is; else the first rank (the least
/// important stat) left out; else compact, leaving out as few ranks as fit. Compact before dropping more keeps a
/// stat (the review score on a 16:10 screen, with every stat shown) in a shorter form.
pub fn fit_plan(normal: &FitMeasure, compact: Option<&FitMeasure>, available: f64) -> FitPlan {
    let ranks = ranks_of(&normal.items);
    let plan = |up_to: u32, compact: bool| FitPlan { up_to, compact };
    if fits(&normal.items, normal.gap, 0, available) {
        return plan(0, false);
    }
    if let Some(&first) = ranks.first() {
        if fits(&normal.items, normal.gap, first, available) {
            return plan(first, false);
        }
    }
    let Some(compact) = compact else {
        return plan(drop_up_to(&normal.items, normal.gap, available), false);
    };
    // From the first rank on: a stat left out as the row narrowed never comes back with the compact styles.
    let fitting = ranks
        .iter()
        .copied()
        .find(|up_to| fits(&compact.items, compact.gap, *up_to, available));
    // None fits: the highest rank. (Without ranks everything is kept, whether it fits or not.)
    plan(
        fitting.unwrap_or_else(|| ranks.last().copied().unwrap_or(0)),
        true,
    )
}
