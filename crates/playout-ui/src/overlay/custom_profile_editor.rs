//! The Custom power profile's settings in the overlay: the port of overlay/CustomProfileEditor.tsx.

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::overlay::{
    PowerProfileConfig, PowerProfileId, WattsBackendStatus, WindowsPowerMode,
};
use playout_shared::types::{PerformanceSettingsPatch, SettingsPatch};

use super::text::{
    fit_watts, format_watts, set_boost_watts, set_sustained_watts, watts_range, with_watts,
};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::slider::Slider;
use crate::components::toggle::Toggle;
use crate::i18n::{use_t, T};
use crate::icons::{Cpu, Flame, Gauge, Rocket, Zap};
use crate::react::{use_force_update, use_ref};
use crate::rt;
use crate::state::settings::SETTINGS_STORE;

/// Windows' power modes, labelled in the current language (built per render, never kept).
fn power_modes(t: &T) -> Vec<SelectOption<WindowsPowerMode>> {
    vec![
        SelectOption::new(
            WindowsPowerMode::Efficiency,
            t.t("overlay.custom.modes.efficiency"),
        ),
        SelectOption::new(
            WindowsPowerMode::Balanced,
            t.t("overlay.custom.modes.balanced"),
        ),
        SelectOption::new(
            WindowsPowerMode::Performance,
            t.t("overlay.custom.modes.performance"),
        ),
    ]
}

#[derive(Props, Clone, PartialEq)]
pub struct CustomProfileEditorProps {
    pub config: PowerProfileConfig,
    pub profiles: IndexMap<PowerProfileId, PowerProfileConfig>,
    /// The power helper when it is ready and wanted: the watts controls show only then.
    #[props(default)]
    pub watts: Option<WattsBackendStatus>,
}

/// The Custom profile's settings (settings.performance.profiles.custom): Windows power mode, CPU maximum, CPU boost
/// and, with the power helper, sustained and boost watts. Sliders keep a local draft and save when they settle.
/// Saving is all: the main process re-applies the profile in effect when its settings change (applying it from here
/// would make it a manual pick and stop the 'Default for games' default from being followed).
#[component]
pub fn CustomProfileEditor(props: CustomProfileEditorProps) -> Element {
    let CustomProfileEditorProps {
        config,
        profiles,
        watts,
    } = props;
    let t = use_t();
    // PORT-NOTE: the original set its `draft` state while rendering when the config changed. A signal must not be
    // written there, so the draft is a ref here and an edit asks for the render.
    let mut draft_ref = use_ref(|| config.clone());
    // A change saved elsewhere (Settings, the other window) replaces the draft.
    let mut seen = use_ref(|| config.clone());
    if *seen.peek() != config {
        seen.set(config.clone());
        draft_ref.set(config);
    }
    let force_update = use_force_update();
    let set_draft = use_callback(move |next: PowerProfileConfig| {
        draft_ref.set(next);
        force_update();
    });
    let save = use_callback(move |edited: PowerProfileConfig| {
        // Never more than the settings accept (200 W), or the whole save is rejected.
        let next = fit_watts(&edited);
        set_draft.call(next.clone());
        let mut profiles = profiles.clone();
        profiles.insert(PowerProfileId::Custom, next);
        // Called now, so the store shows the patch at once; only the save itself takes time.
        let saving = SETTINGS_STORE.update(SettingsPatch {
            performance: Some(PerformanceSettingsPatch {
                profiles: Some(profiles),
                ..Default::default()
            }),
            ..Default::default()
        });
        rt::spawn_detached(async move {
            // The store says it when a save fails.
            let _ = saving.await;
        });
    });
    // What the handlers below edit: the draft as it is when they run.
    let current = move || draft_ref.cloned();

    let draft = current();
    let range = watts_range(watts.as_ref());
    let has_watts = draft.watts.is_some();

    rsx! {
        div { class: "ov-editor", aria_label: t.t("overlay.custom.label"),
            SelectField {
                focus_key: "overlay:custom:mode",
                icon: rsx! { Gauge {} },
                label: t.t("overlay.custom.powerMode"),
                value: draft.power_mode,
                options: power_modes(&t),
                on_change: move |power_mode: WindowsPowerMode| {
                    save.call(PowerProfileConfig { power_mode, ..current() });
                },
            }
            Slider {
                class: "ov-slider",
                focus_key: "overlay:custom:cpuMax",
                icon: rsx! { Cpu {} },
                label: t.t("overlay.custom.cpuMax"),
                value: draft.cpu_max_percent,
                min: 5.0,
                max: 100.0,
                step: 5.0,
                on_change: move |cpu_max_percent: f64| {
                    set_draft.call(PowerProfileConfig { cpu_max_percent, ..current() });
                },
                on_commit: move |cpu_max_percent: f64| {
                    save.call(PowerProfileConfig { cpu_max_percent, ..current() });
                },
            }
            Toggle {
                focus_key: "overlay:custom:boost",
                icon: rsx! { Rocket {} },
                label: t.t("overlay.custom.cpuBoost.label"),
                description: t.t("overlay.custom.cpuBoost.description"),
                checked: draft.cpu_boost,
                on_change: move |cpu_boost: bool| {
                    save.call(PowerProfileConfig { cpu_boost, ..current() });
                },
            }
            if watts.is_some() {
                Toggle {
                    focus_key: "overlay:custom:watts",
                    icon: rsx! { Zap {} },
                    label: t.t("overlay.custom.setWatts.label"),
                    description: t.t("overlay.custom.setWatts.description"),
                    checked: has_watts,
                    on_change: move |on: bool| save.call(with_watts(&current(), on, range)),
                }
                if has_watts {
                    Slider {
                        class: "ov-slider",
                        focus_key: "overlay:custom:sustained",
                        icon: rsx! { Zap {} },
                        label: t.t("overlay.custom.sustained"),
                        value: draft.watts.unwrap_or(range.min),
                        min: range.min,
                        max: range.max,
                        format_value: move |w: f64| format_watts(w),
                        on_change: move |w: f64| set_draft.call(set_sustained_watts(&current(), w)),
                        on_commit: move |w: f64| save.call(set_sustained_watts(&current(), w)),
                    }
                    Slider {
                        class: "ov-slider",
                        focus_key: "overlay:custom:boostWatts",
                        icon: rsx! { Flame {} },
                        label: t.t("overlay.custom.boost"),
                        value: draft.boost_watts.or(draft.watts).unwrap_or(range.min),
                        min: range.min,
                        max: range.max,
                        format_value: move |w: f64| format_watts(w),
                        on_change: move |w: f64| set_draft.call(set_boost_watts(&current(), w)),
                        on_commit: move |w: f64| save.call(set_boost_watts(&current(), w)),
                    }
                }
            }
        }
    }
}
