//! Settings › Appearance: the port of Appearance.tsx.

use dioxus::prelude::*;
use playout_shared::types::{SettingsPatch, UiSettingsPatch};

use super::super::common::{fk, SectionProps};
use crate::components::toggle::Toggle;
use crate::i18n::use_t;
use crate::icons::{Clock, Maximize2, Minimize2, Sparkles};
use crate::state::ui::SettingsSection;

const SECTION: SettingsSection = SettingsSection::Appearance;

/// `{ ui: { ... } }`.
fn ui_patch(ui: UiSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        ui: Some(ui),
        ..Default::default()
    }
}

/// Window, clock and motion options.
#[component]
pub fn AppearanceSection(props: SectionProps) -> Element {
    let patch = props.patch;
    let ui = &props.settings.ui;
    let t = use_t();
    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsAppearance.title")} }
                p { class: "settings-section__lead", {t.t("settingsAppearance.lead")} }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAppearance.window.title")} }
            Toggle {
                focus_key: fk(SECTION, "fullscreen"),
                icon: rsx! { Maximize2 {} },
                label: t.t("settingsAppearance.window.fullscreen.label"),
                description: t.t("settingsAppearance.window.fullscreen.description"),
                checked: ui.start_fullscreen,
                on_change: move |v: bool| {
                    patch.call(ui_patch(UiSettingsPatch {
                        start_fullscreen: Some(v),
                        ..Default::default()
                    }))
                },
            }
            Toggle {
                focus_key: fk(SECTION, "minimize"),
                icon: rsx! { Minimize2 {} },
                label: t.t("settingsAppearance.window.minimize.label"),
                description: t.t("settingsAppearance.window.minimize.description"),
                checked: ui.minimize_while_playing,
                on_change: move |v: bool| {
                    patch.call(ui_patch(UiSettingsPatch {
                        minimize_while_playing: Some(v),
                        ..Default::default()
                    }))
                },
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAppearance.dashboard.title")} }
            Toggle {
                focus_key: fk(SECTION, "clock"),
                icon: rsx! { Clock {} },
                label: t.t("settingsAppearance.dashboard.clock.label"),
                description: t.t("settingsAppearance.dashboard.clock.description"),
                checked: ui.clock24h,
                on_change: move |v: bool| {
                    patch.call(ui_patch(UiSettingsPatch {
                        clock24h: Some(v),
                        ..Default::default()
                    }))
                },
            }
            Toggle {
                focus_key: fk(SECTION, "animations"),
                icon: rsx! { Sparkles {} },
                label: t.t("settingsAppearance.dashboard.animations.label"),
                description: t.t("settingsAppearance.dashboard.animations.description"),
                checked: ui.animations,
                on_change: move |v: bool| {
                    patch.call(ui_patch(UiSettingsPatch {
                        animations: Some(v),
                        ..Default::default()
                    }))
                },
            }
        }
    }
}
