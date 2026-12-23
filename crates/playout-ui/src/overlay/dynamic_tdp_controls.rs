//! Dynamic TDP's controls in the overlay: the port of overlay/DynamicTdpControls.tsx.

use dioxus::prelude::*;
use playout_shared::overlay::{DynamicTdpStatus, DYNAMIC_FPS, DYNAMIC_FPS_PRESETS};

use super::parts::FilterChip;
use super::text::{clamp_target_fps, dynamic_readout, format_fps};
use crate::components::slider::Slider;
use crate::i18n::use_t;
use crate::icons::{Activity, Target};
use crate::react::{use_force_update, use_ref};

#[derive(Props, Clone, PartialEq)]
pub struct DynamicTdpControlsProps {
    /// The target in effect.
    pub target_fps: i64,
    /// The live readout (PerformanceStatus.dynamic).
    #[props(!optional)]
    pub status: Option<DynamicTdpStatus>,
    /// A new target: the caller keeps it as the game's own or as the Settings default.
    pub on_target: EventHandler<i64>,
}

/// Dynamic TDP in the overlay: the live readout ('58 fps · 14 W'), the target presets as chips (one press with a
/// gamepad) and a slider for any other target from 20 to 240 fps.
#[component]
pub fn DynamicTdpControls(props: DynamicTdpControlsProps) -> Element {
    let DynamicTdpControlsProps {
        target_fps,
        status,
        on_target,
    } = props;
    let t = use_t();
    // PORT-NOTE: the original set its `draft` state while rendering when the target changed. A signal must not be
    // written there, so the draft is a ref here and moving the slider asks for the render.
    let mut draft = use_ref(|| target_fps as f64);
    // A target changed elsewhere (Settings, the per-game switch) replaces the draft.
    let mut seen = use_ref(|| target_fps);
    if *seen.peek() != target_fps {
        seen.set(target_fps);
        draft.set(target_fps as f64);
    }
    let force_update = use_force_update();
    let set_draft = move |fps: f64| {
        draft.set(fps);
        force_update();
    };
    let value = *draft.peek();
    let readout = dynamic_readout(status.as_ref());

    rsx! {
        div { class: "ov-editor", aria_label: t.t("overlay.dynamic.label"),
            if !readout.is_empty() {
                div {
                    class: "ov-dynamic__readout",
                    role: "status",
                    aria_live: "polite",
                    Activity { class: "ov-dynamic__icon" }
                    span { "{readout}" }
                }
            }
            div {
                class: "ov-chips",
                role: "radiogroup",
                aria_label: t.t("overlay.dynamic.target"),
                for fps in DYNAMIC_FPS_PRESETS.iter().copied() {
                    FilterChip {
                        key: "{fps}",
                        focus_key: format!("overlay:dynamic:fps:{fps}"),
                        label: format_fps(fps),
                        selected: target_fps == fps,
                        on_press: move |_: ()| on_target.call(fps),
                    }
                }
            }
            Slider {
                class: "ov-slider",
                focus_key: "overlay:dynamic:target",
                icon: rsx! { Target {} },
                label: t.t("overlay.dynamic.target"),
                value,
                min: DYNAMIC_FPS.min as f64,
                max: DYNAMIC_FPS.max as f64,
                step: 5.0,
                format_value: move |v: f64| format_fps(v),
                on_change: set_draft,
                on_commit: move |v: f64| on_target.call(clamp_target_fps(v)),
            }
        }
    }
}
