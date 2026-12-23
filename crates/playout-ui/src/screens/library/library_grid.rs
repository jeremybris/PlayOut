//! The Library's cover grid and its section rail: the port of LibraryGrid.tsx.
//!
//! PORT-NOTE: the original measured the page synchronously inside its layout effects. Here a measurement is a question
//! to the page and its answer, so each measuring step is a task that belongs to the grid (cancelled when it unmounts),
//! and what is worked out from the answers is in plain functions and [`SizeTracker`], which the tests call with
//! measured numbers.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::cover_scale::{
    library_layout, LibraryLayout, LibraryLayoutInput, COVER_WIDTH_U,
};
use playout_shared::types::{Game, LibraryScrollPosition, Platform};

use super::keys::{GRID_KEY, INITIAL_ROWS, LIBRARY_ROW, ROW_OVERSCAN};
use crate::components::game_card::GameCard;
use crate::cx;
use crate::dom::{
    self, ops, use_node_ref, Batch, ListenOptions, NodeRef, ScrollBehavior, ScrollLogicalPosition,
};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_scroll_into_view::scroll_into_view_now;
use crate::i18n::use_t;
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{
    does_focusable_exist, is_focus_within, set_focus, update_all_layouts, use_focusable,
    FocusContext, UseFocusableConfig,
};
use crate::lib::focus_keys::card_focus_key;
use crate::lib::library_scroll::{
    focus_target_after_scroll, scroll_anchor, scroll_top_for, visible_rows, RowGeometry,
};
use crate::lib::library_sections::{rail_entries, section_index_at, LibrarySection};
use crate::lib::library_view::LibrarySort;
use crate::lib::popup_openers::register_card_focuser;
use crate::lib::windowing::{
    card_window, grid_row_layout, merge_segments, same_segments, CardWindowInput, RowLayoutEntry,
    Segment,
};
use crate::react::*;
use crate::rt::spawn;
use crate::state::favorite::copies_for;
use crate::store::Shared;
use crate::window_local::WindowLocal;

#[derive(Props, Clone, PartialEq)]
pub struct LibraryGridProps {
    pub games: Shared<Vec<Game>>,
    pub platforms_by_id: Shared<IndexMap<String, Platform>>,
    /// The game to focus (and keep mounted) first: the tab's remembered card; the first card when absent.
    pub initial_game_id: Option<String>,
    /// Move focus onto the initial card on mount (false keeps focus on the tab or header control that changed the tab).
    pub auto_focus: bool,
    /// Slide direction of the entrance (a tab switch): 1 = from the right, -1 = from the left, 0 = fade only.
    pub direction: i32,
    pub on_open: EventHandler<Game>,
    pub on_card_focus: EventHandler<Game>,
    /// Mounted with no cards (nothing matched): the view focuses its search field instead.
    pub on_empty: EventHandler<()>,
    /// Copies across stores per shown game id (lib/copies.rs), for the count above the store badge.
    pub copies: Shared<HashMap<String, usize>>,
    /// Per shown game id, the id of another copy of the game that is the one downloading (Library: a download of a copy
    /// the card does not show): the card's cover bar follows that copy's progress.
    #[props(default)]
    pub progress_of: Option<Shared<HashMap<String, String>>>,
    /// The sort's sections over `games` (lib/library_sections.rs): D-pad up / down and the rail jump between them.
    pub sections: Shared<Vec<LibrarySection>>,
    pub sort: LibrarySort,
    /// The sort is turned around (Library > Sort picked twice).
    pub sort_reversed: bool,
    /// The view takes input (no modal, not leaving): the section jumps are registered only then.
    pub active: bool,
    /// Where the tab was scrolled when it was last shown (this or an earlier session); None = the top.
    #[props(default)]
    pub initial_scroll: Option<LibraryScrollPosition>,
    /// The grid was scrolled (by the user, a wheel, or a focus move): where to now; None = the top.
    #[props(default)]
    pub on_scroll_change: Option<EventHandler<Option<LibraryScrollPosition>>>,
    /// Cover size, every tab alike (settings.ui.library_cover_scale, set in Settings > Library): a step of covers per
    /// row.
    #[props(default = 1.0)]
    pub cover_scale: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Metrics {
    /// Card height plus the row gap, in px.
    pub row_stride: f64,
    pub card_width: f64,
    pub gap: f64,
    /// The viewport's top padding before the first row, in px.
    pub padding_top: f64,
}

impl Metrics {
    fn geometry(&self) -> RowGeometry {
        RowGeometry {
            row_stride: self.row_stride,
            padding_top: self.padding_top,
        }
    }
}

/// What the page answered about the probe card and the viewport, all read at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct GridReading {
    /// The probe's width in px, with its fraction.
    pub probe_width: f64,
    /// The probe's left margin: the grid's gap.
    pub gap: f64,
    /// The scale the viewport had at that moment (--library-cover-scale).
    pub applied_scale: f64,
    /// The viewport's clientWidth.
    pub client_width: f64,
    pub padding_top: f64,
    pub padding_left: f64,
    pub padding_right: f64,
}

/// The layout and metrics of one measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Measurement {
    pub layout: LibraryLayout,
    pub metrics: Metrics,
}

/// `parseFloat(value) || 0` for a computed length ("24px", "auto").
fn px(value: &str) -> f64 {
    value
        .trim()
        .trim_end_matches("px")
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

/// The columns, card size and row stride for a reading; None when the probe has no size (nothing is laid out).
///
/// The probe is sized like a card at the scale applied then (--library-cover-scale on the viewport), so one --u in px is
/// its width over 240 times that scale; its left margin is the gap. The fitted card (library_layout) then gives the
/// columns, the scale the viewport gets (so the cards, the probe, badges and text follow) and the row stride.
fn measure(reading: &GridReading, cover_scale: f64) -> Option<Measurement> {
    // A NaN width counts as not measured too.
    if reading.probe_width.is_nan() || reading.probe_width <= 0.0 {
        return None;
    }
    let applied = if reading.applied_scale > 0.0 {
        reading.applied_scale
    } else {
        1.0
    };
    let layout = library_layout(LibraryLayoutInput {
        width: reading.client_width - (reading.padding_left + reading.padding_right),
        unit: reading.probe_width / (COVER_WIDTH_U * applied),
        gap: reading.gap,
        scale: cover_scale,
    });
    Some(Measurement {
        layout,
        metrics: Metrics {
            card_width: layout.card_width,
            gap: reading.gap,
            row_stride: layout.card_height + reading.gap,
            padding_top: reading.padding_top,
        },
    })
}

/// The last measurement, and whether a new cover-size step moved the cards.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SizeTracker {
    /// The layout and metrics last measured, so a measurement can tell whether anything changed.
    measured: Option<Measurement>,
    shown_scale: f64,
    rescaled: bool,
}

impl SizeTracker {
    pub fn new(cover_scale: f64) -> Self {
        Self {
            measured: None,
            shown_scale: cover_scale,
            rescaled: false,
        }
    }

    /// Take a new reading: what to show from now on, or None when the columns, the card size, the gap and the top room
    /// are all as they were. A part that did not change keeps its last value (the scale worked out from a rounded width
    /// can differ in its last digits for the same cards).
    ///
    /// The first reading of another step marks the size change ([`SizeTracker::take_rescaled`]) when it moves the cards.
    pub fn read(&mut self, reading: &GridReading, cover_scale: f64) -> Option<Measurement> {
        let change = measure(reading, cover_scale).and_then(|next| self.change_to(next));
        if self.shown_scale != cover_scale {
            self.shown_scale = cover_scale;
            self.rescaled = change.is_some();
        }
        if change.is_some() {
            self.measured = change;
        }
        change
    }

    fn change_to(&self, next: Measurement) -> Option<Measurement> {
        let layout_same = self.measured.filter(|last| {
            last.layout.columns == next.layout.columns
                && last.layout.card_width == next.layout.card_width
        });
        let metrics_same = self.measured.filter(|last| last.metrics == next.metrics);
        if layout_same.is_some() && metrics_same.is_some() {
            return None;
        }
        Some(Measurement {
            layout: layout_same.map_or(next.layout, |last| last.layout),
            metrics: next.metrics,
        })
    }

    /// Whether a step change moved the cards since the last call.
    pub fn take_rescaled(&mut self) -> bool {
        std::mem::take(&mut self.rescaled)
    }
}

/// The scroll_top that centres `row` in the viewport. `padding_top`: the room above the first row as drawn now.
fn recentred_scroll_top(
    row: usize,
    metrics: &Metrics,
    padding_top: f64,
    client_height: f64,
) -> f64 {
    let top = padding_top + row as f64 * metrics.row_stride;
    let room = client_height - (metrics.row_stride - metrics.gap);
    (top - room.max(0.0) / 2.0).max(0.0)
}

/// The viewport's scroll position, height and scroll padding, read at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct ViewportReading {
    pub scroll_top: f64,
    pub client_height: f64,
    pub scroll_padding_top: f64,
    pub scroll_padding_bottom: f64,
}

/// Where to scroll when the focused card moved from index `before` to `now`: None to leave the scroll alone (its old
/// row was not in view: the user scrolled away from it; or its new row is).
pub(super) fn followed_scroll_top(
    before: usize,
    now: usize,
    columns: usize,
    metrics: &Metrics,
    viewport: &ViewportReading,
) -> Option<f64> {
    let row_top =
        |index: usize| metrics.padding_top + (index / columns.max(1)) as f64 * metrics.row_stride;
    let view_top = viewport.scroll_top + viewport.scroll_padding_top;
    let view_bottom = viewport.scroll_top + viewport.client_height - viewport.scroll_padding_bottom;
    let was_top = row_top(before);
    let was_bottom = was_top + metrics.row_stride - metrics.gap;
    // Scrolled away from it (its old row not in view at all): leave the scroll alone.
    if was_bottom <= view_top || was_top >= view_bottom {
        return None;
    }
    let top = row_top(now);
    let bottom = top + metrics.row_stride - metrics.gap;
    if top >= view_top && bottom <= view_bottom {
        return None;
    }
    Some((top - viewport.scroll_padding_top).max(0.0))
}

/// `segments` with the pinned row (and its neighbours) in them, as the next [`card_window`] will have it.
///
/// PORT-NOTE: the original worked its window out in a layout effect, so a pinned row that moved was mounted again before
/// anything looked at the focus. Here the answer takes a trip to the page; without this the focused card would be gone
/// from the focus engine meanwhile, and a grid that lost its focus does not follow the card.
fn with_pinned_row(segments: &[Segment], row_count: usize, pinned_row: usize) -> Vec<Segment> {
    let mounted = segments
        .iter()
        .any(|segment| (segment.start..segment.end).contains(&pinned_row));
    if mounted || pinned_row >= row_count {
        return segments.to_vec();
    }
    let mut runs = segments.to_vec();
    runs.push(Segment {
        start: pinned_row.saturating_sub(ROW_OVERSCAN),
        end: row_count.min(pinned_row + ROW_OVERSCAN + 1),
    });
    merge_segments(&runs)
}

/// The row at the top of the viewport (0 while nothing is measured): the next one once half of a row is past.
fn top_row_of(scroll_top: f64, metrics: Option<&Metrics>) -> usize {
    let Some(metrics) = metrics.filter(|metrics| metrics.row_stride > 0.0) else {
        return 0;
    };
    ((scroll_top - metrics.padding_top) / metrics.row_stride + 0.5)
        .floor()
        .max(0.0) as usize
}

async fn read_grid(viewport: NodeRef, probe: NodeRef) -> Option<GridReading> {
    let mut batch = Batch::new();
    let probe_metrics = batch.push(probe, ops::metrics());
    let probe_style = batch.push(probe, ops::computed_styles(&["width"]));
    let viewport_metrics = batch.push(viewport, ops::metrics());
    let viewport_style = batch.push(viewport, ops::computed_styles(&["--library-cover-scale"]));
    let answers = batch.run().await?;
    let probe = answers.get(probe_metrics)?;
    let viewport = answers.get(viewport_metrics)?;
    let first = |values: Option<Vec<String>>| values.and_then(|values| values.into_iter().next());
    // The computed width keeps the fraction of a px that offset_width rounds away.
    let computed = first(answers.get(probe_style)).map_or(0.0, |width| px(&width));
    Some(GridReading {
        probe_width: if computed > 0.0 {
            computed
        } else {
            probe.offset_width
        },
        gap: probe.margin_left,
        applied_scale: first(answers.get(viewport_style)).map_or(1.0, |scale| px(&scale)),
        client_width: viewport.client_width,
        padding_top: viewport.padding_top,
        padding_left: viewport.padding_left,
        padding_right: viewport.padding_right,
    })
}

async fn read_viewport(viewport: NodeRef) -> Option<ViewportReading> {
    let mut batch = Batch::new();
    let metrics = batch.push(viewport, ops::metrics());
    let style = batch.push(
        viewport,
        ops::computed_styles(&["scroll-padding-top", "scroll-padding-bottom"]),
    );
    let answers = batch.run().await?;
    let metrics = answers.get(metrics)?;
    let style: Vec<String> = answers.get(style).unwrap_or_default();
    let padding = |index: usize| style.get(index).map_or(0.0, |value| px(value));
    Some(ViewportReading {
        scroll_top: metrics.scroll_top,
        client_height: metrics.client_height,
        scroll_padding_top: padding(0),
        scroll_padding_bottom: padding(1),
    })
}

/// The grid shown is putting a saved scroll back and has not focused its card yet.
static RESTORING: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Whether the grid is still putting its tab's scroll back, after which it focuses a card itself.
///
/// PORT-NOTE: an addition. In the original that was done before the Library's focus recovery (a zero timeout) ran; here
/// it takes a few answers from the page, and a recovery in between would focus the first card and scroll to it.
pub(super) fn grid_is_restoring() -> bool {
    RESTORING.with(Cell::get)
}

fn set_restoring(restoring: bool) {
    RESTORING.with(|cell| cell.set(restoring));
}

/// The card that pins its row. `n` tells two pins of the same card apart (each one is a new pin, as each state object
/// was in the original).
#[derive(Debug, Clone, PartialEq)]
struct Pinned {
    id: Option<String>,
    index: usize,
    n: u64,
}

/// What the measuring tasks need of the newest render.
#[derive(Clone)]
struct Latest {
    row_count: usize,
    pinned_row: usize,
    metrics: Option<Metrics>,
    columns: usize,
    games: Shared<Vec<Game>>,
    index_by_id: Rc<HashMap<String, usize>>,
    on_scroll_change: Option<EventHandler<Option<LibraryScrollPosition>>>,
    cover_scale: f64,
}

/// The cover grid: a CSS grid of GameCards inside a vertical scroll viewport. The cover-size step picks the number
/// of columns (six at today's size on a 16:9 screen) and the covers are sized so the row fills the width between the
/// side insets (playout_shared cover_scale library_layout). Windowed: only the rows near the viewport (plus ROW_OVERSCAN
/// on each side and the focused card's row) are mounted; omitted runs are spacers spanning exactly that many grid
/// rows, so scrollIntoView and the scrollbar position stay right with thousands of games. A container of the focus
/// engine that remembers its last focused card. Re-keyed per tab by the parent, so a tab switch starts from the top
/// with the tab's remembered card focused.
#[component]
pub fn LibraryGrid(props: LibraryGridProps) -> Element {
    let LibraryGridProps {
        games,
        platforms_by_id,
        initial_game_id,
        auto_focus,
        direction,
        on_open,
        on_card_focus,
        on_empty,
        copies,
        progress_of,
        sections,
        sort,
        sort_reversed,
        active,
        initial_scroll,
        on_scroll_change,
        cover_scale,
    } = props;
    let t = use_t();
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(GRID_KEY.to_string()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        ..Default::default()
    });
    let viewport = use_node_ref();
    let probe = use_node_ref();

    let index_by_id = use_memo_with(games.clone(), |games| {
        let indices: HashMap<String, usize> = games
            .iter()
            .enumerate()
            .map(|(index, game)| (game.id.clone(), index))
            .collect();
        Rc::new(indices)
    });
    let count = games.len();

    // ---- the focused card pins its row (and its neighbours) in the window ------------------------------
    // Kept as the game's id and resolved to an index every render, so the pin follows the card when the list
    // is re-sorted or grows (a scan inserting games before it) instead of protecting a stale row.
    let mut pinned = use_signal(|| Pinned {
        id: initial_game_id.clone(),
        index: initial_game_id
            .as_ref()
            .and_then(|id| index_by_id.get(id).copied())
            .unwrap_or(0),
        n: 0,
    });
    let pin = use_callback(move |(id, index): (String, usize)| {
        let n = pinned.peek().n + 1;
        pinned.set(Pinned {
            id: Some(id),
            index,
            n,
        });
    });
    let pin_now = pinned();
    let known = pin_now
        .id
        .as_ref()
        .and_then(|id| index_by_id.get(id).copied());
    // A pinned game that left the list (hidden, removed): stay around where it was.
    let pinned_index = known.unwrap_or_else(|| pin_now.index.min(count.saturating_sub(1)));
    // A section jump or rail click to a card that may not be mounted yet: pinned (so its row mounts), scrolled to
    // the top of the viewport, then focused once it is registered.
    let mut pending_jump = use_ref(|| None::<String>);
    let handle_card_focus = use_callback({
        let index_by_id = index_by_id.clone();
        move |game: Game| {
            let index = index_by_id.get(&game.id).copied().unwrap_or(0);
            pin.call((game.id.clone(), index));
            // A jump whose card never arrived (filtered away meanwhile) must not snatch focus later.
            let pending = pending_jump.cloned();
            if pending.is_some() && pending.as_ref() != Some(&game.id) {
                pending_jump.set(None);
                // It may have been the restored scroll's card: nothing is left to wait for.
                set_restoring(false);
            }
            on_card_focus.call(game);
        }
    });
    // The rail marks the section at the top of the viewport (it follows a wheel scroll, not only the focus).
    let mut top_index = use_signal(|| 0_usize);

    // ---- measurements: columns and card size from the viewport width, the gap and --u from a probe card ------
    let mut metrics_state = use_signal(|| None::<Metrics>);
    let mut layout_state = use_signal(|| {
        library_layout(LibraryLayoutInput {
            width: 0.0,
            unit: 1.0,
            gap: 0.0,
            scale: cover_scale,
        })
    });
    let metrics = metrics_state();
    let layout = layout_state();
    let columns = (layout.columns as usize).max(1);

    // ---- the window of mounted rows ----------------------------------------------------------------------
    let row_count = count.div_ceil(columns);
    let pinned_row = pinned_index / columns;
    // The first render already mounts the pinned (remembered) row: the initial-focus effect below runs
    // before the first measurement's re-render, so its card must exist by then.
    let mut segments_state = use_signal(|| {
        let mut runs = vec![Segment {
            start: 0,
            end: row_count.min(INITIAL_ROWS),
        }];
        runs.extend(card_window(&CardWindowInput {
            count: row_count,
            pinned: vec![pinned_row],
            overscan: ROW_OVERSCAN,
            ..Default::default()
        }));
        merge_segments(&runs)
    });
    let segments = with_pinned_row(&segments_state.read(), row_count, pinned_row);
    let latest = use_latest(Latest {
        row_count,
        pinned_row,
        metrics,
        columns,
        games: games.clone(),
        index_by_id: index_by_id.clone(),
        on_scroll_change,
        cover_scale,
    });

    // ---- cover size: measured again for the new step, the remembered card kept in view ----
    // A step change that moves the cards marks the size change the scroll effect below consumes. A step that gives the
    // same layout (several small steps can share a count on a narrow window) changes nothing, so it marks nothing: a
    // left-over mark would re-centre the remembered card on the next unrelated resize. A new fitted size is measured
    // again once applied too: the room above the first row follows the card height (library.css).
    // PORT-NOTE: the mark is made by whichever measurement first sees the new step (the resize observer's answer can
    // come before the one the step change asked for).
    let mut tracker = use_ref(|| SizeTracker::new(cover_scale));
    let measure_metrics = use_callback(move |_: ()| {
        spawn(async move {
            let Some(reading) = read_grid(viewport, probe).await else {
                return;
            };
            let scale = latest.read().cover_scale;
            let change = tracker.write().read(&reading, scale);
            if let Some(next) = change {
                set_if_changed(&mut layout_state, next.layout);
                set_if_changed(&mut metrics_state, Some(next.metrics));
            }
        });
    });
    let applied_scale = layout.effective_scale;
    use_layout_effect_with((cover_scale, applied_scale), move |_| {
        measure_metrics.call(())
    });
    use_mount(move || dom::observe_resize(viewport, move |_| measure_metrics.call(())));

    // ---- the tab's scroll: reported as the user scrolls, put back when the tab is shown again ------------
    // Reported only once the saved scroll was put back, so the mount at the top does not overwrite it.
    let mut scroll_restored = use_ref(|| false);
    // The rows to mount and the section at the top for where the viewport is now; `true`: report the scroll too.
    let sync_window = use_callback(move |report: bool| {
        spawn(async move {
            let Some(view) = viewport.metrics().await else {
                return;
            };
            let now = latest.cloned();
            let next = card_window(&CardWindowInput {
                count: now.row_count,
                pinned: vec![now.pinned_row],
                scroll_left: view.scroll_top,
                client_width: view.client_height,
                padding_left: now.metrics.map_or(0.0, |m| m.padding_top),
                stride: now.metrics.map_or(0.0, |m| m.row_stride),
                overscan: ROW_OVERSCAN,
            });
            let same = same_segments(&segments_state.peek(), &next);
            if !same {
                segments_state.set(next);
            }
            let first_row = top_row_of(view.scroll_top, now.metrics.as_ref());
            set_if_changed(&mut top_index, first_row * now.columns);
            if !report || !scroll_restored.cloned() {
                return;
            }
            if let (Some(metrics), Some(on_scroll_change)) = (now.metrics, now.on_scroll_change) {
                on_scroll_change.call(scroll_anchor(
                    &now.games,
                    now.columns,
                    &metrics.geometry(),
                    view.scroll_top,
                ));
            }
        });
    });

    use_layout_effect_with((row_count, pinned_row, metrics), move |_| {
        sync_window.call(false)
    });
    use_mount(move || {
        dom::listen(viewport, "scroll", ListenOptions::FRAME, move |_| {
            sync_window.call(true)
        })
    });

    // After a size change the remembered card's row (it moved: new card height, new column count) is centred in the
    // viewport, so the focus stays on the same game in view.
    let recentre = use_callback(move |_: ()| {
        spawn(async move {
            let Some(view) = viewport.metrics().await else {
                return;
            };
            let now = latest.cloned();
            let Some(metrics) = now.metrics else { return };
            // the room above the first row as drawn now (the measured one can trail the new size by a render)
            let padding_top = if view.padding_top > 0.0 {
                view.padding_top
            } else {
                metrics.padding_top
            };
            viewport.set_scroll_top(recentred_scroll_top(
                now.pinned_row,
                &metrics,
                padding_top,
                view.client_height,
            ));
            sync_window.call(true);
        });
    });
    // only after a size change's measurement
    use_layout_effect_with((metrics, columns), move |(metrics, _)| {
        if metrics.is_some() && tracker.write().take_rescaled() {
            recentre.call(());
        }
    });

    // The focused card moved in the list while it kept focus (a download started and the Downloads part took it to the
    // top, or a finished one went back among the games): its row is scrolled into view, focus left where it is, so a
    // controller is never left on a card off screen. Only when its old row was in view: a user who scrolled away from
    // the focused card (mouse wheel, which moves neither focus nor the pin) keeps the place they scrolled to.
    let mut last_pinned = use_ref(|| (pin_now.id.clone(), pinned_index));
    let follow = use_callback(move |(before, after): (usize, usize)| {
        spawn(async move {
            let Some(view) = read_viewport(viewport).await else {
                return;
            };
            let now = latest.cloned();
            let Some(metrics) = now.metrics else { return };
            let Some(top) = followed_scroll_top(before, after, now.columns, &metrics, &view) else {
                return;
            };
            viewport.scroll_to(None, Some(top), ScrollBehavior::Auto);
            sync_window.call(true);
        });
    });
    use_layout_effect_with(
        (pin_now.id.clone(), pinned_index, metrics, columns),
        move |(id, index, metrics, _)| {
            let (before_id, before_index) = last_pinned.cloned();
            last_pinned.set((id.clone(), *index));
            if id.is_none() || before_id != *id || before_index == *index {
                return;
            }
            if metrics.is_none() || !is_focus_within(GRID_KEY) {
                return;
            }
            follow.call((before_index, *index));
        },
    );

    // The set of mounted focusables changed: refresh the focus engine's spatial layout.
    use_effect_with((segments.clone(), columns), |_| update_all_layouts());

    // ---- sections: D-pad up / down (Ctrl+Up / Down) and the rail jump to a section's first game -----------
    let jump_to = use_callback(move |index: usize| {
        let Some(id) = latest.read().games.get(index).map(|game| game.id.clone()) else {
            return;
        };
        spawn(async move {
            // The section's first row at the top (minus the viewport's scroll padding, so the focus ring shows).
            let view = read_viewport(viewport).await.unwrap_or_default();
            let now = latest.cloned();
            // The list may have changed while the page answered.
            let index = now.index_by_id.get(&id).copied().unwrap_or(index);
            let metrics = now.metrics.unwrap_or_default();
            let row = index / now.columns;
            let top = metrics.padding_top + row as f64 * metrics.row_stride;
            viewport.scroll_to(
                None,
                Some((top - view.scroll_padding_top).max(0.0)),
                ScrollBehavior::Auto,
            );
            // Pinned only now: the effect below then focuses the card after this scroll, never before it.
            pending_jump.set(Some(id.clone()));
            pin.call((id, index));
        });
    });
    // The cover menu (Preferred Copy, a game that re-sorted far away) and the Library's focus recovery focus a game's
    // card through the grid, which scrolls to it first when it is not mounted. A copy the grid does not show
    // resolves to the copy that now stands for its game; false when the grid has none of them.
    use_mount(move || {
        register_card_focuser(LIBRARY_ROW, move |game_id: &str| {
            let index_by_id = latest.read().index_by_id.clone();
            let found = std::iter::once(game_id.to_string())
                .chain(copies_for(game_id).iter().map(|copy| copy.id.clone()))
                .find_map(|id| index_by_id.get(&id).copied().map(|index| (id, index)));
            let Some((id, index)) = found else {
                return false;
            };
            let key = card_focus_key(LIBRARY_ROW, &id);
            if does_focusable_exist(&key) {
                set_focus(&key);
            } else {
                jump_to.call(index);
            }
            true
        })
    });

    // Every jump sets a new pin, so this runs after its commit; a row mounted by the scroll arrives with segments.
    // PORT-NOTE: the original asked the focus engine whether the card was there. Here a parent's effects run before its
    // children's, which register them, so the rows this render mounted are looked at instead; `set_focus` waits for the
    // registrations.
    use_effect_with((pin_now, segments.clone()), {
        let index_by_id = index_by_id.clone();
        move |(_, segments)| {
            let Some(id) = pending_jump.cloned() else {
                return;
            };
            let Some(index) = index_by_id.get(&id) else {
                // The list no longer has it: the Library's focus recovery need not wait for it.
                set_restoring(false);
                return;
            };
            let row = index / columns;
            if !segments
                .iter()
                .any(|segment| (segment.start..segment.end).contains(&row))
            {
                return;
            }
            pending_jump.set(None);
            update_all_layouts();
            set_focus(&card_focus_key(LIBRARY_ROW, &id));
            set_restoring(false);
        }
    });

    let step_section = use_callback({
        let sections = sections.clone();
        move |delta: isize| -> bool {
            if !is_focus_within(GRID_KEY) || sections.len() < 2 {
                return false;
            }
            let target = section_index_at(&sections, pinned_index)
                .and_then(|current| current.checked_add_signed(delta))
                .and_then(|index| sections.get(index));
            // No section that way: the press moves focus as usual (up to the header, down to Import).
            let Some(target) = target else {
                return false;
            };
            jump_to.call(target.start);
            true
        }
    });
    let section_prev: ActionHandler = Rc::new(move |_, _| step_section.call(-1));
    let section_next: ActionHandler = Rc::new(move |_, _| step_section.call(1));
    use_action_handlers(
        [
            (ButtonAction::SectionPrev, section_prev),
            (ButtonAction::SectionNext, section_next),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        Some(active),
    );

    // ---- initial scroll and focus ------------------------------------------------------------------------
    // A tab left scrolled opens scrolled the same (once the first measurement tells where its rows are), and then
    // focuses its remembered card if that is on screen, else the top row's first card: focusing an off-screen card
    // would scroll the view back to it. A tab left at the top (or whose saved game is gone) focuses its remembered card
    // on mount, as before.
    let restore_scroll = initial_scroll
        .as_ref()
        .is_some_and(|position| index_by_id.contains_key(&position.game_id));
    // on mount only: the parent re-keys the grid per tab
    use_mount({
        let games = games.clone();
        let index_by_id = index_by_id.clone();
        let initial_game_id = initial_game_id.clone();
        move || {
            set_restoring(restore_scroll && auto_focus && !games.is_empty());
            if !restore_scroll {
                scroll_restored.set(true);
            }
            if !auto_focus {
                return;
            }
            let Some(first) = games.first() else {
                on_empty.call(());
                return;
            };
            if restore_scroll {
                return;
            }
            let target = initial_game_id
                .filter(|id| index_by_id.contains_key(id))
                .unwrap_or_else(|| first.id.clone());
            set_focus(&card_focus_key(LIBRARY_ROW, &target));
        }
    });
    use_unmount(|| set_restoring(false));
    let focus_after_restore = use_callback(move |initial_game_id: Option<String>| {
        spawn(async move {
            // The scroll_top answered is where the page stopped (the end of a list that got shorter).
            let view = read_viewport(viewport).await;
            sync_window.call(false);
            let now = latest.cloned();
            let target = match (view, now.metrics) {
                (Some(view), Some(metrics)) if auto_focus && !now.games.is_empty() => {
                    // Only rows clear of the viewport's scroll padding: focusing a card inside that band scrolls it out
                    // of it (a card's scrollIntoView with gamepad or keyboard input), which would move the view off the
                    // saved position.
                    let rows = visible_rows(
                        view.scroll_top + view.scroll_padding_top,
                        (view.client_height - view.scroll_padding_top - view.scroll_padding_bottom)
                            .max(0.0),
                        &metrics.geometry(),
                        now.row_count,
                    );
                    focus_target_after_scroll(
                        &now.games,
                        now.columns,
                        initial_game_id.as_deref(),
                        &now.index_by_id,
                        rows,
                    )
                }
                _ => None,
            };
            let Some(target) = target else {
                set_restoring(false);
                return;
            };
            // Pinned so its row is mounted; focused by the pending-jump effect once it is.
            let index = now.index_by_id.get(&target).copied().unwrap_or(0);
            pending_jump.set(Some(target.clone()));
            pin.call((target, index));
        });
    });
    // once, when the first measurement arrives
    use_layout_effect_with(metrics, {
        let index_by_id = index_by_id.clone();
        move |metrics| {
            let Some(metrics) = metrics else { return };
            if scroll_restored.cloned() {
                return;
            }
            scroll_restored.set(true);
            let top = initial_scroll.as_ref().and_then(|position| {
                scroll_top_for(position, &index_by_id, columns, &metrics.geometry())
            });
            let Some(top) = top else {
                set_restoring(false);
                // PORT-NOTE: in the original the cards had their measured size before the focused one was scrolled into
                // view. Here that scroll can be asked for before the answer to the first measurement, for a card that
                // then moves down as the rows above it grow: it is asked for again.
                if is_focus_within(GRID_KEY) {
                    scroll_into_view_now(
                        viewport.query(".library__card[data-focused=true]"),
                        ScrollLogicalPosition::Center,
                        ScrollLogicalPosition::Nearest,
                        false,
                    );
                }
                return;
            };
            viewport.set_scroll_top(top);
            focus_after_restore.call(initial_game_id);
        }
    });

    let render_card = |game: &Game| {
        rsx! {
            GameCard {
                key: "{game.id}",
                game: game.clone(),
                row_id: LIBRARY_ROW,
                platform: platforms_by_id.get(&game.platform_id).cloned(),
                on_select: on_open,
                on_focus: handle_card_focus,
                copies: copies.get(&game.id).copied(),
                progress_id: progress_of.as_ref().and_then(|of| of.get(&game.id).cloned()),
                class: "library__card",
            }
        }
    };

    let mut children: Vec<Element> = Vec::new();
    for entry in grid_row_layout(&segments, row_count) {
        match entry {
            RowLayoutEntry::Spacer { row, rows } => children.push(rsx! {
                Spacer { key: "spacer:{row}", rows }
            }),
            RowLayoutEntry::Row { row } => {
                let first = row * columns;
                let last = count.min(first + columns);
                children.extend(games[first..last].iter().map(render_card));
            }
        }
    }

    let current = section_index_at(&sections, top_index().min(count.saturating_sub(1)));
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{viewport}",
                class: cx!(
                    "library__viewport",
                    (direction == 1).then_some("library__viewport--from-right"),
                    (direction == -1).then_some("library__viewport--from-left")
                ),
                style: "--library-cover-scale: {layout.effective_scale};",
                div { "data-ref": "{probe}", class: "library__probe", aria_hidden: "true" }
                div {
                    "data-ref": "{focusable.node}",
                    class: "library__grid",
                    role: "list",
                    aria_label: t.t("library.grid.label"),
                    style: "--cols: {columns};",
                    {children.into_iter()}
                }
            }
            SectionRail {
                sections,
                sort,
                reversed: sort_reversed,
                current,
                on_jump: jump_to,
                on_wheel: move |delta_y: f64| viewport.scroll_by(0.0, delta_y, ScrollBehavior::Auto),
            }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
struct SectionRailProps {
    sections: Shared<Vec<LibrarySection>>,
    sort: LibrarySort,
    /// The sort is turned around: the A–Z rail reads Z..A, '#'.
    reversed: bool,
    /// The section shown at the top of the viewport.
    current: Option<usize>,
    on_jump: EventHandler<usize>,
    /// The rail sits beside the scroller, not in it: a wheel over it scrolls the grid.
    on_wheel: EventHandler<f64>,
}

/// The scroll rail at the right edge of the grid: A–Z (and #) for the title sorts, the sections' short labels
/// (days, playtime bands) for the others. A click or tap jumps to that section; letters no game starts with are
/// dimmed. Not a focus stop: a controller jumps with the D-pad instead.
#[component]
fn SectionRail(props: SectionRailProps) -> Element {
    let SectionRailProps {
        sections,
        sort,
        reversed,
        current,
        on_jump,
        on_wheel,
    } = props;
    let t = use_t();
    // `current` picks the part of a playable-first list whose letters the title rail jumps to (rail_entries).
    let entries = use_memo_with(
        (sections.clone(), sort, reversed, current),
        |(sections, sort, reversed, current)| {
            rail_entries(sections, *sort, Some(27), *reversed, *current)
        },
    );
    let current_start = current
        .and_then(|current| sections.get(current))
        .map(|section| section.start);
    if entries.len() < 2 {
        return rsx! {};
    }
    rsx! {
        nav {
            class: "library__rail",
            aria_label: t.t("library.grid.rail"),
            onwheel: move |event: WheelEvent| on_wheel.call(event.delta().strip_units().y),
            for (i , entry) in entries.into_iter().enumerate() {
                button {
                    key: "{entry.label}:{i}",
                    r#type: "button",
                    tabindex: "-1",
                    class: cx!(
                        "library__rail-entry",
                        entry.target.is_none().then_some("library__rail-entry--empty"),
                        (entry.target.is_some() && entry.target == current_start)
                            .then_some("library__rail-entry--current")
                    ),
                    disabled: entry.target.is_none(),
                    onclick: move |_| {
                        if let Some(target) = entry.target {
                            on_jump.call(target);
                        }
                    },
                    "{entry.label}"
                }
            }
        }
    }
}

/// Stands in for `rows` omitted grid rows: it spans that many implicit (card-height) tracks, so the tracks
/// and the gaps between them add up to exactly the omitted height (a fixed-height box on one track would not
/// grow the track and would overflow the rows below it).
#[component]
fn Spacer(rows: usize) -> Element {
    rsx! {
        div {
            class: "library__spacer",
            style: "grid-row: span {rows};",
            "data-omitted-rows": "{rows}",
            aria_hidden: "true",
        }
    }
}
