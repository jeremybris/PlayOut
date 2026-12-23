//! A flex row that leaves its least important children out when it is too narrow: the port of hooks/useDropToFit.ts.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::LazyLock;

use dioxus::prelude::*;
use regex::Regex;

use crate::dom::{self, ops, Batch, ElementMetrics, NodeRef};
use crate::lib::stat_fit::{fit_plan, FitItem, FitMeasure, FitPlan};
use crate::react::*;
use crate::rt;

/// A child that may be left out when its row is too narrow: `fit-drop-1` goes first, then 2 and so on.
static DROP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)fit-drop-([0-9]+)(?-u:\b)").expect("a valid pattern"));
/// On the row while it is measured: every child shown at its natural width (styles.css).
const MEASURING: &str = "fit-measuring";
/// On the row when it is compact: tighter gaps, and each child's `fit-short` form instead of its `fit-full` one.
pub const COMPACT: &str = "fit-compact";

/// The row's children as they are laid out now.
fn collect(row: &ElementMetrics, children: &[ElementMetrics]) -> FitMeasure {
    // Layout units: the game page opens with a scale(0.97) animation, and an element's rect is scaled with it while
    // client_width is not.
    let scale = if row.offset_width > 0.0 {
        row.rect.width / row.offset_width
    } else {
        1.0
    };
    let scale = if scale == 0.0 { 1.0 } else { scale };
    let items = children
        .iter()
        .map(|child| FitItem {
            width: child.rect.width / scale + child.margin_left + child.margin_right,
            drop: DROP_RE
                .captures(&child.class_name)
                .and_then(|found| found[1].parse().ok()),
        })
        .collect();
    FitMeasure {
        items,
        gap: row.column_gap,
    }
}

/// Measure the row both ways and plan it. `None` when it is not in the page.
///
/// One batch, so one task in the page: the forced layouts are never painted. `compact_now` is whether the row carries
/// the compact class, which is put back after.
async fn measure(row: NodeRef, compact_now: bool) -> Option<FitPlan> {
    let mut batch = Batch::new();
    batch.push(row, ops::add_class(&[MEASURING]));
    batch.push(row, ops::remove_class(&[COMPACT]));
    let normal_row = batch.push(row, ops::metrics());
    let normal_children = batch.push(row, ops::children_metrics());
    batch.push(row, ops::add_class(&[COMPACT]));
    let compact_row = batch.push(row, ops::metrics());
    let compact_children = batch.push(row, ops::children_metrics());
    batch.push(row, ops::toggle_class(COMPACT, compact_now));
    let final_row = batch.push(row, ops::metrics());
    batch.push(row, ops::remove_class(&[MEASURING]));
    let done = batch.run().await?;
    let normal = collect(&done.get(normal_row)?, &done.get(normal_children)?);
    let compact = collect(&done.get(compact_row)?, &done.get(compact_children)?);
    let row = done.get(final_row)?;
    let available = row.client_width - row.padding_left - row.padding_right;
    Some(fit_plan(&normal, Some(&compact), available))
}

/// For a flex row whose children marked `fit-drop-<rank>` may be left out (lowest rank first) when the row is too
/// narrow: how it fits (stat_fit's fit_plan): the rank at or below which they must be left out (0: none), and whether
/// the row is compact (`fit-compact`: its children's shorter forms, measured too). Measured from the real widths
/// whenever the row is resized, the fonts load or `content_key` (what the children show) changes. The caller hides the
/// dropped children with the `fit-dropped` class and puts `fit-compact` on the row when `compact`.
///
/// PORT-NOTE: the original measured before the first paint (useLayoutEffect); here the measurement comes back from the
/// page, so the row can show every child for the frame before it. The row's compact class is not read from the element:
/// it is the one the caller renders from the last plan.
pub fn use_drop_to_fit(node: NodeRef, content_key: &str) -> FitPlan {
    let mut plan = use_signal(|| FitPlan {
        up_to: 0,
        compact: false,
    });
    use_layout_effect_with((node, content_key.to_string()), move |&(row, _)| {
        let live = Rc::new(Cell::new(true));
        // One measurement at a time, and one more after it when something changed meanwhile, so the last answer is
        // always the newest layout's.
        let running = Rc::new(Cell::new(false));
        let again = Rc::new(Cell::new(false));
        let start: Rc<dyn Fn()> = {
            let live = live.clone();
            Rc::new(move || {
                again.set(true);
                if running.replace(true) {
                    return;
                }
                let (live, running, again) = (live.clone(), running.clone(), again.clone());
                rt::spawn_detached(async move {
                    while live.get() && again.replace(false) {
                        let compact_now = plan.peek().compact;
                        let next = measure(row, compact_now).await;
                        if let (true, Some(next)) = (live.get(), next) {
                            set_if_changed(&mut plan, next);
                        }
                    }
                    running.set(false);
                });
            })
        };
        start();
        let fonts = {
            let start = start.clone();
            rt::spawn_detached(async move {
                dom::fonts_ready().await;
                start();
            })
        };
        let stop_observing = dom::observe_resize(row, move |_entries| start());
        move || {
            live.set(false);
            fonts.cancel();
            stop_observing();
        }
    });
    plan()
}

/// The classes of a child of a `use_drop_to_fit` row: its rank, and `fit-dropped` while it is left out.
pub fn drop_class(rank: u32, up_to: u32) -> String {
    if rank <= up_to {
        format!("fit-drop-{rank} fit-dropped")
    } else {
        format!("fit-drop-{rank}")
    }
}
