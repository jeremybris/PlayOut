//! The bar under the Library's tab strip while its tabs do not fit. The port of TabScrollBar.tsx.

use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;

use super::use_tab_scroll::smooth_scrolls;
use crate::cx;
use crate::dom::{self, ops, use_node_ref, Batch, ListenOptions, NodeRef, ScrollBehavior};
use crate::lib::h_scroll::{
    page_target, scroll_left_for_thumb, thumb_geometry, ScrollMetrics, ThumbGeometry,
};
use crate::react::*;
use crate::rt::spawn;

/// A pointer dragging the pill.
#[derive(Clone, Copy)]
struct Drag {
    id: i32,
    x: f64,
    /// The pill's left edge when the drag started.
    left: f64,
    /// The pointer has moved since it went down.
    moved: bool,
}

fn scroll_metrics(viewport: &dom::ElementMetrics) -> ScrollMetrics {
    ScrollMetrics {
        scroll_width: viewport.scroll_width,
        client_width: viewport.client_width,
        scroll_left: viewport.scroll_left,
    }
}

/// `event.pointerType === 'mouse' && event.button !== 0`.
fn is_other_mouse_button(event: &PointerEvent) -> bool {
    event.pointer_type() == "mouse" && event.trigger_button() != Some(MouseButton::Primary)
}

#[derive(Props, Clone, PartialEq)]
pub struct TabScrollBarProps {
    /// The strip's scrolling box (.library__tabs).
    pub viewport_ref: NodeRef,
    /// The strip itself (max-content wide): its resizes move the pill.
    pub strip_ref: NodeRef,
}

/// The bar under the tab strip while its tabs do not fit: a rounded track with a pill in the accent colour, as wide as
/// the visible share of the tabs (shorter the further there is to scroll) and placed at the scrolled fraction. Drag the
/// pill to scroll; press the track beside it to page toward the press. Decorative for assistive technology (the tabs
/// themselves are the tablist), so aria-hidden.
#[component]
pub fn TabScrollBar(props: TabScrollBarProps) -> Element {
    let TabScrollBarProps {
        viewport_ref,
        strip_ref,
    } = props;
    let track_ref = use_node_ref();
    let thumb_ref = use_node_ref();
    let mut geometry = use_ref(ThumbGeometry::default);
    let mut dragging = use_signal(|| false);
    let mut drag = use_ref(|| None::<Drag>);
    // Ends the listener that follows the pointer while the pill is dragged.
    let mut stop_moves = use_ref(|| None::<Unsubscribe>);

    let update = use_callback(move |_: ()| {
        spawn(async move {
            let mut batch = Batch::new();
            let viewport = batch.push(viewport_ref, ops::metrics());
            let track = batch.push(track_ref, ops::metrics());
            let Some(done) = batch.run().await else {
                return;
            };
            let (Some(viewport), Some(track)) = (done.get(viewport), done.get(track)) else {
                return;
            };
            let track_width = track.client_width;
            // The pill is never shorter than three times its height, so it stays a pill and easy to grab.
            let min_thumb = track_width.min(track.client_height * 3.0);
            let next = thumb_geometry(&scroll_metrics(&viewport), track_width, min_thumb);
            geometry.set(next);
            let mut batch = Batch::new();
            batch.push(
                thumb_ref,
                ops::set_style("width", Some(&format!("{}px", next.width))),
            );
            batch.push(
                thumb_ref,
                ops::set_style("transform", Some(&format!("translateX({}px)", next.left))),
            );
            batch.run_detached();
        });
    });

    use_effect_every_render(move || update.call(()));

    use_effect_with((viewport_ref, strip_ref), move |&(viewport, strip)| {
        unsubscribe_all(vec![
            dom::listen(viewport, "scroll", ListenOptions::FRAME, move |_| {
                update.call(())
            }),
            dom::listen(
                NodeRef::window(),
                "resize",
                ListenOptions::FRAME,
                move |_| update.call(()),
            ),
            dom::observe_resize(viewport, move |_| update.call(())),
            dom::observe_resize(strip, move |_| update.call(())),
            dom::observe_resize(track_ref, move |_| update.call(())),
        ])
    });

    let mut end_moves = move || {
        let stop = stop_moves.replace(None);
        if let Some(stop) = stop {
            stop();
        }
    };
    use_unmount(move || end_moves());

    // PORT-NOTE: the original left out the events whose target is the pill; the pill's own handler stops those that
    // would do something here.
    let on_track_down = move |event: PointerEvent| {
        if is_other_mouse_button(&event) {
            return;
        }
        event.prevent_default();
        let client_x = event.client_coordinates().x;
        spawn(async move {
            let mut batch = Batch::new();
            let viewport = batch.push(viewport_ref, ops::metrics());
            let track = batch.push(track_ref, ops::rect());
            let Some(done) = batch.run().await else {
                return;
            };
            let (Some(viewport), Some(track)) = (done.get(viewport), done.get(track)) else {
                return;
            };
            let x = client_x - track.left;
            let left = page_target(x, &geometry(), &scroll_metrics(&viewport));
            let behavior = if smooth_scrolls().await {
                ScrollBehavior::Smooth
            } else {
                ScrollBehavior::Auto
            };
            viewport_ref.scroll_to(Some(left), None, behavior);
        });
    };

    let move_to = use_callback(move |(pointer_id, client_x): (i32, f64)| {
        let Some(current) = drag().filter(|drag| drag.id == pointer_id) else {
            return;
        };
        drag.set(Some(Drag {
            moved: true,
            ..current
        }));
        spawn(async move {
            let mut batch = Batch::new();
            let viewport = batch.push(viewport_ref, ops::metrics());
            let track = batch.push(track_ref, ops::metrics());
            let Some(done) = batch.run().await else {
                return;
            };
            let (Some(viewport), Some(track)) = (done.get(viewport), done.get(track)) else {
                return;
            };
            viewport_ref.set_scroll_left(scroll_left_for_thumb(
                current.left + client_x - current.x,
                &scroll_metrics(&viewport),
                track.client_width,
                geometry().width,
            ));
        });
    });

    let on_thumb_down = move |event: PointerEvent| {
        if is_other_mouse_button(&event) {
            return;
        }
        event.prevent_default();
        event.stop_propagation();
        drag.set(Some(Drag {
            id: event.pointer_id(),
            x: event.client_coordinates().x,
            left: geometry().left,
            moved: false,
        }));
        thumb_ref.set_pointer_capture(event.pointer_id());
        // PORT-NOTE: the original's onPointerMove, listened to only while the pill is dragged: an rsx handler would
        // cost a round trip for every move over the pill.
        end_moves();
        stop_moves.set(Some(dom::listen(
            thumb_ref,
            "pointermove",
            ListenOptions::FRAME,
            move |event| move_to.call((event.pointer_id, event.client_x)),
        )));
        dragging.set(true);
    };

    let mut end_drag = move |pointer_id: i32| {
        if drag().map(|drag| drag.id) != Some(pointer_id) {
            return;
        }
        drag.set(None);
        end_moves();
        dragging.set(false);
    };
    let on_thumb_up = move |event: PointerEvent| {
        // Moves come once a frame: the last one may still be on its way. A press that never moved scrolls nothing (a
        // page the track was asked for may still be scrolling).
        let client_x = event.client_coordinates().x;
        if drag().is_some_and(|drag| drag.moved || drag.x != client_x) {
            move_to.call((event.pointer_id(), client_x));
        }
        end_drag(event.pointer_id());
    };
    let on_thumb_cancel = move |event: PointerEvent| end_drag(event.pointer_id());

    rsx! {
        div {
            "data-ref": "{track_ref}",
            class: "library__tabs-scrollbar",
            aria_hidden: "true",
            onpointerdown: on_track_down,
            div {
                "data-ref": "{thumb_ref}",
                class: cx!(
                    "library__tabs-scrollbar-thumb",
                    dragging().then_some("library__tabs-scrollbar-thumb--dragging")
                ),
                onpointerdown: on_thumb_down,
                onpointerup: on_thumb_up,
                onpointercancel: on_thumb_cancel,
            }
        }
    }
}
