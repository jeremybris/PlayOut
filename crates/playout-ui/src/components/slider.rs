//! The focusable range control: the port of Slider.tsx.

use std::rc::Rc;

use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;

use crate::cx;
use crate::dom::{use_node_ref, NodeRef};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::input::focus::{ArrowPressHandler, Direction};
use crate::react::*;
use crate::rt::{self, spawn, Timer};

/// Idle time after the last arrow press before `on_commit` fires (pointer drags commit on release).
const COMMIT_IDLE_MS: u64 = 300;

#[derive(Props, Clone, PartialEq)]
pub struct SliderProps {
    #[props(default, into)]
    pub label: Option<String>,
    #[props(default, into)]
    pub description: Option<String>,
    /// 24u glyph left of the label (e.g. `Volume2 {}`).
    #[props(default)]
    pub icon: Option<Element>,
    pub value: f64,
    #[props(default = 0.0)]
    pub min: f64,
    #[props(default = 100.0)]
    pub max: f64,
    #[props(default = 1.0)]
    pub step: f64,
    /// Every change (arrow press, drag).
    pub on_change: EventHandler<f64>,
    /// Settled value: after a drag ends or 300 ms after the last arrow press. Use it for API calls.
    #[props(default)]
    pub on_commit: Option<EventHandler<f64>>,
    /// Text right of the track; default `{value}%` when max is 100, else the number.
    #[props(default)]
    pub format_value: Option<Callback<f64, String>>,
    #[props(default, into)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub disabled: bool,
    #[props(default, into)]
    pub class: Option<String>,
    /// `'aria-label'`.
    #[props(default, into)]
    pub aria_label: Option<String>,
}

/// `Math.round`: halves go up, also below zero.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `value` on the nearest step from `min`, inside `min..=max`, without binary rounding noise.
fn clamp(value: f64, min: f64, max: f64, step: f64) -> f64 {
    let stepped = js_round((value - min) / step) * step + min;
    let fixed: f64 = format!("{stepped:.6}").parse().unwrap_or(stepped);
    max.min(min.max(fixed))
}

/// The props the callbacks read when they run (the `latest` ref).
#[derive(Clone, Copy)]
struct Latest {
    value: f64,
    on_change: EventHandler<f64>,
    on_commit: Option<EventHandler<f64>>,
}

/// The slider's scale: `[min, max, step]`.
#[derive(Clone, Copy)]
struct Scale {
    min: f64,
    max: f64,
    step: f64,
}

/// The value under the pointer; the current value when the track is not laid out.
async fn value_from_pointer(
    track: NodeRef,
    latest: CopyValue<Latest>,
    scale: Scale,
    client_x: f64,
) -> f64 {
    let rect = track.rect().await;
    let Some(rect) = rect.filter(|rect| rect.width > 0.0) else {
        return latest().value;
    };
    let ratio = (client_x - rect.left) / rect.width;
    let Scale { min, max, step } = scale;
    clamp(min + ratio * (max - min), min, max, step)
}

/// Focusable range control: left/right adjust by `step` (consuming the direction), drag or tap the track to set.
#[component]
pub fn Slider(props: SliderProps) -> Element {
    let SliderProps {
        value,
        min,
        max,
        step,
        disabled,
        ..
    } = props;
    let track = use_node_ref();
    // PORT-NOTE: `dragging` was state, but nothing rendered from it; as a ref it is also up to date for a move that
    // arrives before the next render.
    let mut dragging = use_ref(|| false);
    let mut commit_timer = use_ref(|| None::<Timer>);
    let latest = use_latest(Latest {
        value,
        on_change: props.on_change,
        on_commit: props.on_commit,
    });
    use_unmount(move || rt::clear_timeout(commit_timer.replace(None)));

    let schedule_commit = use_callback(move |next: f64| {
        rt::clear_timeout(commit_timer.replace(None));
        let timer = rt::set_timeout(COMMIT_IDLE_MS, move || {
            commit_timer.set(None);
            if let Some(on_commit) = latest().on_commit {
                on_commit.call(next);
            }
        });
        commit_timer.set(Some(timer));
    });

    let on_arrow_press: ArrowPressHandler = Rc::new(move |direction, _details| {
        let delta = match direction {
            Direction::Right => step,
            Direction::Left => -step,
            Direction::Up | Direction::Down => return true,
        };
        let current = latest();
        let next = clamp(current.value + delta, min, max, step);
        if next != current.value {
            current.on_change.call(next);
            schedule_commit.call(next);
        }
        // Consume left/right even at the ends so focus never jumps sideways out of a slider.
        false
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: props.focus_key,
        disabled: Some(disabled),
        on_arrow_press: Some(on_arrow_press),
        ..Default::default()
    });

    // PORT-NOTE: the track is measured in the page, so a pointer's value is known a moment after its event. These
    // tasks belong to the component and run in the order of the events, so the last position wins.
    let follow_pointer = move |client_x: f64| {
        let scale = Scale { min, max, step };
        spawn(async move {
            let next = value_from_pointer(track, latest, scale, client_x).await;
            let current = latest();
            if next != current.value {
                current.on_change.call(next);
            }
        });
    };
    let on_pointer_down = move |event: PointerEvent| {
        if disabled || event.trigger_button() != Some(MouseButton::Primary) {
            return;
        }
        event.prevent_default();
        track.set_pointer_capture(event.pointer_id());
        dragging.set(true);
        follow_pointer(event.client_coordinates().x);
    };
    let on_pointer_move = move |event: PointerEvent| {
        if dragging() {
            follow_pointer(event.client_coordinates().x);
        }
    };
    // PORT-NOTE: the end of a drag waits for the positions before it (it asks the page after them) and commits from an
    // effect, once the value the last one set has come back in the props: `latest.current.value` on release was that.
    let mut drags_ended = use_signal(|| 0_u32);
    let on_pointer_up = use_callback(move |event: PointerEvent| {
        if !dragging.replace(false) {
            return;
        }
        let pointer_id = event.pointer_id();
        spawn(async move {
            if track.has_pointer_capture(pointer_id).await {
                track.release_pointer_capture(pointer_id);
            }
            drags_ended += 1;
        });
    });
    use_effect_with(drags_ended(), move |ended| {
        let current = latest();
        if let (true, Some(on_commit)) = (*ended > 0, current.on_commit) {
            on_commit.call(current.value);
        }
    });

    let ratio = if max > min {
        (value - min) / (max - min)
    } else {
        0.0
    };
    let percent = format!("{}%", js_round(ratio.clamp(0.0, 1.0) * 1000.0) / 10.0);
    let text = match props.format_value {
        Some(format_value) => format_value.call(value),
        None if max == 100.0 && min == 0.0 => format!("{}%", js_round(value)),
        None => value.to_string(),
    };
    let aria_label = props.aria_label.or_else(|| props.label.clone());
    let label = props.label.filter(|label| !label.is_empty());
    let description = props.description.filter(|text| !text.is_empty());

    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("control", "slider", disabled.then_some("control--disabled"), props.class),
            role: "slider",
            aria_label,
            aria_valuemin: "{min}",
            aria_valuemax: "{max}",
            aria_valuenow: "{value}",
            aria_valuetext: "{text}",
            aria_disabled: disabled.then_some("true"),
            ..control.props,
            if let Some(icon) = props.icon {
                span { class: "control__icon", {icon} }
            }
            if label.is_some() || description.is_some() {
                div { class: "control__text",
                    if let Some(label) = label {
                        span { class: "control__label", "{label}" }
                    }
                    if let Some(description) = description {
                        span { class: "control__desc", "{description}" }
                    }
                }
            }
            div { class: "slider__body",
                div {
                    "data-ref": "{track}",
                    class: "slider__track",
                    onpointerdown: on_pointer_down,
                    onpointermove: on_pointer_move,
                    onpointerup: on_pointer_up,
                    onpointercancel: on_pointer_up,
                    div { class: "slider__fill", width: "{percent}" }
                    div { class: "slider__thumb", left: "{percent}" }
                }
                span { class: "slider__value", "{text}" }
            }
        }
    }
}
