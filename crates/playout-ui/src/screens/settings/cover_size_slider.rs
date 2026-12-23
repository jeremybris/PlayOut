//! The Library cover-size slider (Settings > Library): the port of CoverSizeSlider.tsx.

use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;
use playout_shared::cover_scale::{
    cover_scale_index, library_layout, step_cover_scale, LibraryLayoutInput, COVER_SCALE_STEPS,
};
use playout_shared::translate_vars;

use super::cover_size::cover_size_button_keys;
use crate::components::select_field::{SelectMenu, SelectOption};
use crate::cx;
use crate::dom::{self, use_node_ref, DomEvent, EventReply, ListenOptions, NodeRef};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ChevronDown, Minus, Plus};
use crate::input::focus::FocusDetails;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::state::ui::{use_ui_store, InputMethod};

/// A wheel (or a trackpad's stream of small wheel events) changes one step per this many ms at most.
const WHEEL_STEP_MS: i64 = 120;

/// The last step's index.
const LAST: usize = COVER_SCALE_STEPS.len() - 1;

#[derive(Props, Clone, PartialEq)]
pub struct CoverSizeSliderProps {
    /// The current step (settings.ui.library_cover_scale).
    pub value: f64,
    /// A new step: the covers of every Library tab follow it.
    pub on_change: EventHandler<f64>,
    /// The track's focus key; − and + take cover_size_button_keys(focus_key).
    #[props(into)]
    pub focus_key: String,
    /// The covers per row of each step (COVER_SCALE_STEPS order) at the Library's width, shown as the value. Left out:
    /// the counts of a 16:9 screen (10 down to 4).
    #[props(default)]
    pub per_row: Option<Vec<u32>>,
    /// `(engaged, focus_left)`. The player is at the control: one of its parts has the focus, the pointer is over it or
    /// the diamond is being dragged. Called on every change of that (the cover preview shows while it is true).
    /// `focus_left` is true when it ended because the focus moved off the control (to another row), rather than only
    /// the pointer leaving it.
    #[props(default)]
    pub on_engaged_change: Option<EventHandler<(bool, bool)>>,
}

/// The props the callbacks read when they run (the `latest` ref).
#[derive(Clone, Copy)]
struct Latest {
    value: f64,
    on_change: EventHandler<f64>,
}

/// Take `next` as the step, unless it is the one already.
fn change_to(mut latest: CopyValue<Latest>, next: f64) {
    let on_change = {
        let mut current = latest.write();
        if next == current.value {
            return;
        }
        // Kept at once, so presses faster than a render each step from the last one.
        current.value = next;
        current.on_change
    };
    on_change.call(next);
}

/// One step bigger (1) or smaller (-1).
fn step(latest: CopyValue<Latest>, delta: i32) {
    let value = latest.read().value;
    change_to(latest, step_cover_scale(value, delta));
}

/// The step under the pointer; `None` when the rail is not laid out.
async fn index_at(rail: NodeRef, client_x: f64) -> Option<usize> {
    let rect = rail.rect().await.filter(|rect| rect.width > 0.0)?;
    let ratio = ((client_x - rect.left) / rect.width).clamp(0.0, 1.0);
    Some((ratio * LAST as f64).round() as usize)
}

/// `onClick={atEnd ? undefined : props.onClick}`: a button at its end neither takes the click nor keeps it from the
/// elements around it.
fn click_unless(at_end: bool, mut props: Vec<Attribute>) -> Vec<Attribute> {
    if at_end {
        for attribute in props.iter_mut().filter(|a| a.name == "onclick") {
            // In its place: Dioxus compares a spread by position and name.
            *attribute = onclick(|_: MouseEvent| {});
        }
    }
    props
}

/// `dom::listen_sync` for the wheel; a test reads the answer in `LAST_REPLY`.
fn listen_wheel(
    target: NodeRef,
    mut handler: impl FnMut(&DomEvent) -> EventReply + 'static,
) -> Unsubscribe {
    dom::listen_sync(target, "wheel", ListenOptions::DEFAULT, move |event| {
        let reply = handler(event);
        #[cfg(test)]
        LAST_REPLY.set(reply);
        reply
    })
}

/// What the last wheel event was answered (a unit test has no page to give the answer to).
#[cfg(test)]
pub(super) static LAST_REPLY: crate::window_local::WindowLocal<std::cell::Cell<EventReply>> =
    crate::window_local::WindowLocal::new(|| std::cell::Cell::new(EventReply::NONE));

/// The Library cover-size slider (Settings > Library): "−" on the left, a track whose diamond marks the step, "+" on
/// the right, and the covers per row the step gives as text. The left end is the smallest size. Drag the diamond (it
/// snaps to the steps), tap the track, turn the wheel over it or press − / +; with a controller, A on the track opens a
/// list of the sizes and on − / + it changes the size, and every direction moves the focus as on any settings row (Left
/// from − to the section list).
#[component]
pub fn CoverSizeSlider(props: CoverSizeSliderProps) -> Element {
    let CoverSizeSliderProps {
        value,
        on_change,
        focus_key,
        per_row,
        on_engaged_change,
    } = props;
    let t = use_t();
    let index = cover_scale_index(value);
    let keys = cover_size_button_keys(&focus_key);
    let latest = use_latest(Latest { value, on_change });

    // − and + stay focus stops at the ends (dimmed, A does nothing), so a focused one never loses the focus.
    let press_smaller = use_callback(move |_: ()| step(latest, -1));
    let smaller = use_focusable_control(FocusableControlOptions {
        focus_key: Some(keys.smaller),
        on_press: Some(press_smaller),
        ..Default::default()
    });
    let press_larger = use_callback(move |_: ()| step(latest, 1));
    let larger = use_focusable_control(FocusableControlOptions {
        focus_key: Some(keys.larger),
        on_press: Some(press_larger),
        ..Default::default()
    });
    let mut menu_open = use_signal(|| false);
    let open_menu = use_callback(move |_: ()| menu_open.set(true));
    let track = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(open_menu),
        ..Default::default()
    });

    // ---- pointer: drag the diamond or tap the track (snapping to the nearest step) -------------------------------
    let rail = use_node_ref();
    let mut dragging = use_signal(|| false);
    // PORT-NOTE: the rail is measured in the page, so the step under a pointer is known a moment after its event. These
    // tasks belong to the component and run in the order of the events, so the last position wins.
    let follow_pointer = move |client_x: f64| {
        spawn(async move {
            if let Some(i) = index_at(rail, client_x).await {
                change_to(latest, COVER_SCALE_STEPS[i.min(LAST)]);
            }
        });
    };
    let track_node = track.node;
    let focus_track = track.focus_self;
    let on_pointer_down = move |event: PointerEvent| {
        if event.trigger_button() != Some(MouseButton::Primary) {
            return;
        }
        event.prevent_default();
        track_node.set_pointer_capture(event.pointer_id());
        dragging.set(true);
        focus_track.call(FocusDetails::source("mouse"));
        follow_pointer(event.client_coordinates().x);
    };
    let on_pointer_move = move |event: PointerEvent| {
        if *dragging.peek() {
            follow_pointer(event.client_coordinates().x);
        }
    };
    let on_pointer_up = use_callback(move |event: PointerEvent| {
        if !*dragging.peek() {
            return;
        }
        dragging.set(false);
        follow_pointer(event.client_coordinates().x);
        // Only when it has the capture (the page checks).
        track_node.release_pointer_capture(event.pointer_id());
    });

    // ---- wheel: down (or right) = bigger, up (or left) = smaller -------------------------------------------------
    // A listener the page waits for, not a passive one: the wheel over the control changes the size and must not also
    // scroll the settings page under it.
    let group = use_node_ref();
    let value_node = use_node_ref();
    let mut last_wheel = use_ref(|| 0_i64);
    use_mount(move || {
        listen_wheel(group, move |event| {
            let delta = if event.delta_y != 0.0 {
                event.delta_y
            } else {
                event.delta_x
            };
            if delta == 0.0 {
                return EventReply::NONE;
            }
            let now = rt::date_now();
            if now - last_wheel() >= WHEEL_STEP_MS {
                last_wheel.set(now);
                step(latest, if delta > 0.0 { 1 } else { -1 });
            }
            EventReply::PREVENT_DEFAULT
        })
    });

    // ---- engaged: focus on any part, the pointer over it, or a drag ----------------------------------------------
    // The pointer over it counts only while the mouse is the input in use: a cursor left resting on the control must not
    // keep the preview over the rows the D-pad moves on to.
    let mut hovered = use_signal(|| false);
    let mouse = use_ui_store(|s| s.input_method == InputMethod::Mouse);
    let focused = smaller.focused || larger.focused || track.focused;
    let engaged = focused || (hovered() && mouse) || dragging();
    let report_engaged = use_latest(on_engaged_change);
    // Whether a part had the focus when the control was last engaged, to tell the focus leaving from the pointer
    // leaving.
    let mut was_focused = use_ref(|| false);
    use_effect_with((engaged, focused), move |&(engaged, focused)| {
        let focus_left = !engaged && was_focused() && !focused;
        if engaged {
            was_focused.set(focused);
        }
        let report = *report_engaged.read();
        if let Some(report) = report {
            report.call((engaged, focus_left));
        }
    });

    let step_text = |index: usize| {
        let columns = per_row
            .as_ref()
            .and_then(|counts| counts.get(index).copied())
            .unwrap_or_else(|| {
                library_layout(LibraryLayoutInput {
                    width: 0.0,
                    unit: 1.0,
                    gap: 0.0,
                    scale: COVER_SCALE_STEPS[index],
                })
                .columns
            });
        t.tv(
            "settingsLibrary.coverSize.perRow",
            translate_vars! { "count" => columns },
        )
    };
    let value_text = step_text(index);
    let menu = menu_open().then(|| {
        rsx! {
            SelectMenu::<usize> {
                anchor: value_node,
                align_end: true,
                focus_key: format!("{}:menu", track.focus_key),
                label: t.t("settingsLibrary.coverSize.label"),
                value: index,
                options: (0..COVER_SCALE_STEPS.len())
                    .map(|i| SelectOption::new(i, step_text(i)))
                    .collect::<Vec<_>>(),
                on_select: move |picked: usize| {
                    menu_open.set(false);
                    change_to(latest, COVER_SCALE_STEPS[picked.min(LAST)]);
                },
                on_close: move |_: ()| menu_open.set(false),
            }
        }
    });
    let position = |i: usize| format!("{}%", i as f64 / LAST as f64 * 100.0);
    rsx! {
        div {
            "data-ref": "{group}",
            class: "cover-size",
            role: "group",
            aria_label: t.t("settingsLibrary.coverSize.label"),
            onpointerenter: move |event: PointerEvent| {
                if event.pointer_type() == "mouse" {
                    set_if_changed(&mut hovered, true);
                }
            },
            onpointerleave: move |_| {
                set_if_changed(&mut hovered, false);
            },
            button {
                "data-ref": "{smaller.node}",
                r#type: "button",
                class: "cover-size__button",
                aria_label: t.t("settingsLibrary.coverSize.smaller"),
                aria_disabled: (index == 0).then_some("true"),
                ..click_unless(index == 0, smaller.props),
                Minus { aria_hidden: "true" }
            }
            div {
                "data-ref": "{track.node}",
                class: cx!("cover-size__track", dragging().then_some("cover-size__track--drag")),
                role: "slider",
                aria_label: t.t("settingsLibrary.coverSize.label"),
                aria_orientation: "horizontal",
                aria_valuemin: "1",
                aria_valuemax: "{COVER_SCALE_STEPS.len()}",
                aria_valuenow: "{index + 1}",
                aria_valuetext: "{value_text}",
                onpointerdown: on_pointer_down,
                onpointermove: on_pointer_move,
                onpointerup: on_pointer_up,
                onpointercancel: on_pointer_up,
                "aria-expanded": if menu_open() { "true" } else { "false" },
                // A tap sets the size under it (above); only A / Enter open the list.
                ..click_unless(true, track.props),
                div { "data-ref": "{rail}", class: "cover-size__rail",
                    for (i, s) in COVER_SCALE_STEPS.into_iter().enumerate() {
                        span {
                            key: "{s}",
                            class: cx!("cover-size__tick", (s == 1.0).then_some("cover-size__tick--default")),
                            left: position(i),
                            aria_hidden: "true",
                        }
                    }
                    span {
                        class: "cover-size__thumb",
                        left: position(index),
                        aria_hidden: "true",
                    }
                }
            }
            button {
                "data-ref": "{larger.node}",
                r#type: "button",
                class: "cover-size__button",
                aria_label: t.t("settingsLibrary.coverSize.larger"),
                aria_disabled: (index == LAST).then_some("true"),
                ..click_unless(index == LAST, larger.props),
                Plus { aria_hidden: "true" }
            }
            // A click on the value opens the list, as A on the track does.
            span {
                "data-ref": "{value_node}",
                class: "cover-size__value",
                aria_hidden: "true",
                onclick: move |event: MouseEvent| {
                    event.stop_propagation();
                    open_menu.call(());
                },
                "{value_text}"
                span { class: "select__chevron", ChevronDown {} }
            }
        }
        {menu}
    }
}
