//! A row that mounts only the cards near its visible part: the port of WindowedCards.tsx.

use std::collections::HashSet;

use dioxus::prelude::*;

use crate::components::row_track::use_row_track;
use crate::dom::{self, ops, Batch, ListenOptions};
use crate::input::focus::update_all_layouts;
use crate::lib::windowing::{card_window, same_segments, CardWindowInput, Segment};
use crate::react::*;
use crate::rt::spawn;

/// Cards rendered beyond each edge of the visible track (design 6.9).
const OVERSCAN: usize = 6;
/// Cards mounted before the track could be measured (first paint).
const INITIAL_COUNT: usize = 16;

#[derive(Props, Clone, PartialEq)]
pub struct WindowedCardsProps<T: Clone + PartialEq + 'static> {
    pub items: Vec<T>,
    pub item_key: Callback<T, String>,
    /// Must return a keyed element (a GameCard).
    pub render: Callback<(T, usize), Element>,
    /// Keys of items that stay mounted whatever is visible: the row's focused / last focused card, which
    /// the focus engine's `save_last_focused_child` and the LB/RB row steps rely on.
    #[props(default)]
    pub pinned_keys: Option<Vec<Option<String>>>,
}

/// The indices of the pinned items, in the items' order.
fn pinned_indices<T: Clone + 'static>(
    items: &[T],
    item_key: Callback<T, String>,
    pinned_keys: Option<&[Option<String>]>,
) -> Vec<usize> {
    let wanted: HashSet<&str> = pinned_keys
        .unwrap_or_default()
        .iter()
        .filter_map(Option::as_deref)
        .collect();
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if out.len() >= wanted.len() {
            break;
        }
        if wanted.contains(item_key.call(item.clone()).as_str()) {
            out.push(i);
        }
    }
    out
}

/// Renders only the cards near the visible part of the enclosing Row's track (plus OVERSCAN on each side and
/// around every pinned card); the omitted runs are replaced by spacers of the exact width, so scrollWidth,
/// scrollIntoView, the track's ::after inset and wheel panning behave as if every card were mounted.
/// Must be rendered directly inside a Row (it reads the track through RowTrackContext).
#[component]
pub fn WindowedCards<T: Clone + PartialEq + 'static>(props: WindowedCardsProps<T>) -> Element {
    let track = use_row_track();
    let items = &props.items;
    let count = items.len();
    let mut segments = use_signal(|| {
        vec![Segment {
            start: 0,
            end: count.min(INITIAL_COUNT),
        }]
    });

    let pinned = pinned_indices(items, props.item_key, props.pinned_keys.as_deref());
    let latest = use_latest((count, pinned.clone()));

    // A callback: the task it starts belongs to this component, whoever calls it (the listener, the observer).
    let measure = use_callback(move |_: ()| {
        let Some(track) = track else { return };
        spawn(async move {
            let mut batch = Batch::new();
            let track_slot = batch.push(track, ops::metrics());
            let card_slot = batch.push(track.query(".card"), ops::metrics());
            let Some(done) = batch.run().await else {
                return;
            };
            let Some(metrics) = done.get(track_slot) else {
                return;
            };
            let stride = done
                .get(card_slot)
                .map_or(0.0, |card| card.offset_width + metrics.column_gap);
            let (count, pinned) = latest.cloned();
            let next = card_window(&CardWindowInput {
                count,
                pinned,
                scroll_left: metrics.scroll_left,
                client_width: metrics.client_width,
                padding_left: metrics.padding_left,
                stride,
                overscan: OVERSCAN,
            });
            let same = same_segments(&segments.peek(), &next);
            if !same {
                segments.set(next);
            }
        });
    });

    // Re-measure when the list or the pinned cards change (`latest` was updated above). The items themselves count, not
    // only how many there are: other cards may have another width.
    use_layout_effect_with((track, items.clone(), pinned), move |_| measure.call(()));

    use_effect_with(track, move |track| {
        let Some(track) = *track else {
            return no_cleanup();
        };
        let stop_scroll = dom::listen(track, "scroll", ListenOptions::FRAME, move |_| {
            measure.call(())
        });
        let stop_resize = dom::observe_resize(track, move |_| measure.call(()));
        cleanup(move || {
            stop_scroll();
            stop_resize();
        })
    });

    // The set of mounted focusables changed: refresh the focus engine's spatial layout.
    use_effect_with(segments(), |_| update_all_layouts());

    let spacer = |from: usize, to: usize| {
        rsx! {
            Spacer { key: "spacer:{from}", count: to - from }
        }
    };
    let mut children: Vec<Element> = Vec::new();
    let mut cursor = 0;
    for segment in segments.read().iter() {
        let start = segment.start.min(count);
        let end = segment.end.min(count);
        if start > cursor {
            children.push(spacer(cursor, start));
        }
        for i in start.max(cursor)..end {
            children.push(props.render.call((items[i].clone(), i)));
        }
        cursor = cursor.max(end);
    }
    if cursor < count {
        children.push(spacer(cursor, count));
    }
    rsx! {
        {children.into_iter()}
    }
}

/// The width of `count` omitted cards and their gaps (the flex gap after the spacer stands in for the last one).
#[component]
fn Spacer(count: usize) -> Element {
    rsx! {
        div {
            class: "row__spacer",
            style: "--n: {count};",
            "data-omitted": "{count}",
            aria_hidden: "true",
        }
    }
}
