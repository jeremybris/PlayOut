//! The overlay's power profiles: the port of overlay/ProfileSection.tsx.

use dioxus::prelude::*;
use futures::channel::oneshot;
use playout_shared::api::ApplyPowerProfileOptions;
use playout_shared::overlay::{
    PowerHelperState, PowerProfileId, WattsBackendStatusState, DYNAMIC_FPS,
};
use playout_shared::translate_vars;
use playout_shared::types::{PerformanceSettingsDynamic, PerformanceSettingsPatch, SettingsPatch};

use super::custom_profile_editor::CustomProfileEditor;
use super::dynamic_tdp_controls::DynamicTdpControls;
use super::overlay_store::{use_overlay_store, OVERLAY_STORE};
use super::parts::{ChoiceCard, OverlayGroup};
use super::running_game::use_running_game;
use super::shared::use_running_game_id;
use super::text::{
    dynamic_available, profile_choices, profile_detail, profile_label, shown_choice,
    watts_backend_text, watts_ready, ProfileChoice,
};
use crate::components::button::{Button, ButtonVariant};
use crate::components::toggle::Toggle;
use crate::dom;
use crate::i18n::use_t;
use crate::icons::{
    Activity, Download, Feather, Gauge, Leaf, Rocket, SlidersHorizontal, Zap, ZapOff,
};
use crate::input::focus::set_focus;
use crate::lib::library::display_title;
use crate::rt;
use crate::rt::spawn;
use crate::state::settings::{use_settings_store, SETTINGS_STORE};

/// `PROFILE_ICONS[choice]`.
fn profile_icon(choice: ProfileChoice) -> Element {
    match choice {
        ProfileChoice::Dynamic => rsx! { Activity {} },
        ProfileChoice::Silent => rsx! { Leaf {} },
        ProfileChoice::Balanced => rsx! { Feather {} },
        ProfileChoice::Performance => rsx! { Rocket {} },
        ProfileChoice::Custom => rsx! { SlidersHorizontal {} },
        ProfileChoice::None => rsx! { ZapOff {} },
    }
}

/// `void applyProfile(..)`.
fn apply_profile(choice: ProfileChoice, for_game: Option<Option<String>>, target_fps: Option<i64>) {
    let options = target_fps.map(|fps| ApplyPowerProfileOptions {
        target_fps: u32::try_from(fps).ok(),
    });
    rt::spawn_detached(OVERLAY_STORE.apply_profile(choice, for_game, options));
}

/// POWER PROFILE: the cards, the per-game switch, the Custom editor and the power helper's install action. With the
/// power helper ready the cards are Dynamic TDP (the default: watts follow a target frame rate), Custom watts and Off
/// (a fallback profile saved before the helper runs, and shows, as Dynamic TDP); without it the fallback profiles
/// Silent, Balanced, Performance, Custom and Off.
#[component]
pub fn ProfileSection() -> Element {
    let performance = use_overlay_store(|s| s.performance.clone());
    let settings = use_settings_store(|s| s.settings.clone());
    // An empty id counts as no game, as in the original.
    let game_id = use_running_game_id().filter(|id| !id.is_empty());
    let game = use_running_game();
    let mut editing = use_signal(|| false);
    let mut installing = use_signal(|| false);
    let t = use_t();

    let performance = performance.as_ref();
    let performance_settings = settings.as_deref().map(|s| &s.performance);
    let watts = performance.map(|p| &p.watts);
    let helper = performance.and_then(|p| p.helper);

    let use_watts = performance_settings.map_or(true, |p| p.use_watts);
    let ready = watts_ready(watts, use_watts);
    let dynamic = dynamic_available(helper);
    let active = shown_choice(
        ProfileChoice::from(performance.and_then(|p| p.active)),
        helper,
    );
    let choices = profile_choices(helper);
    let for_game = performance.is_some_and(|p| p.game_profile.is_some());
    let profiles = performance_settings.map(|p| &p.profiles);
    let dynamic_status = performance.and_then(|p| p.dynamic.clone());
    let target_fps = dynamic_status
        .as_ref()
        .map(|d| d.target_fps)
        .or_else(|| performance_settings.map(|p| p.dynamic.target_fps))
        .unwrap_or(DYNAMIC_FPS.default);

    let pick = {
        let game_id = game_id.clone();
        move |choice: ProfileChoice| match &game_id {
            // With the per-game switch on, a new pick becomes the game's profile too; Off clears it.
            Some(id) if for_game => {
                let own = (choice != ProfileChoice::None).then(|| id.clone());
                apply_profile(choice, Some(own), None);
            }
            _ => apply_profile(choice, None, None),
        }
    };

    let set_for_game = {
        let game_id = game_id.clone();
        move |on: bool| {
            let Some(id) = game_id.clone() else {
                return;
            };
            if !on {
                apply_profile(active, Some(None), None);
                return;
            }
            let choice = match active {
                ProfileChoice::None if dynamic => ProfileChoice::Dynamic,
                ProfileChoice::None => ProfileChoice::Balanced,
                active => active,
            };
            let target = (choice == ProfileChoice::Dynamic).then_some(target_fps);
            apply_profile(choice, Some(Some(id)), target);
        }
    };

    let set_target = {
        let game_id = game_id.clone();
        let dynamic_settings = performance_settings.map(|p| p.dynamic.clone());
        move |fps: i64| {
            // The game's own target with "Use for <game>", else the default target (Settings › System).
            if let Some(id) = game_id.clone().filter(|_| for_game) {
                apply_profile(ProfileChoice::Dynamic, Some(Some(id)), Some(fps));
            } else if let Some(dynamic) = dynamic_settings.clone() {
                let patch = SettingsPatch {
                    performance: Some(PerformanceSettingsPatch {
                        dynamic: Some(PerformanceSettingsDynamic {
                            target_fps: fps,
                            ..dynamic
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                // Called now, so the store shows the patch at once; only the save itself takes time.
                let saving = SETTINGS_STORE.update(patch);
                rt::spawn_detached(async move {
                    saving.await;
                });
            }
        }
    };

    let install = move |_: ()| {
        if installing() {
            return;
        }
        installing.set(true);
        // The install goes on when the section unmounts (the in-game overlay closes for it); only the flag is the
        // component's.
        let (done, finished) = oneshot::channel::<()>();
        rt::spawn_detached(async move {
            OVERLAY_STORE.install_helper().await;
            let _ = done.send(());
        });
        spawn(async move {
            let _ = finished.await;
            installing.set(false);
        });
    };

    let watts_state = watts.map(|w| w.state);
    let outdated = helper == Some(PowerHelperState::Outdated);
    let needs_update = use_watts && outdated && watts_state == Some(WattsBackendStatusState::Ready);
    let not_installed = use_watts && watts_state == Some(WattsBackendStatusState::NotInstalled);

    let error = performance
        .and_then(|p| p.error.clone())
        .filter(|error| !error.is_empty());
    let aside = error.map(|error| {
        rsx! {
            span { class: "ov-group__warn", role: "status", "{error}" }
        }
    });

    let title = t.t("overlay.profiles.title");
    let cards_class = if choices.len() < 5 {
        format!("ov-cards ov-cards--{}", choices.len())
    } else {
        "ov-cards".to_string()
    };
    let cards = choices.iter().map(|&choice| {
        let pick = pick.clone();
        let is_dynamic = choice == ProfileChoice::Dynamic;
        let config = choice
            .as_power_choice()
            .and_then(|choice| profiles?.get(&choice.profile_id()?));
        rsx! {
            ChoiceCard {
                key: "{choice}",
                focus_key: "overlay:profile:{choice}",
                icon: profile_icon(choice),
                title: if dynamic && choice == ProfileChoice::Custom {
                    t.t("overlay.profiles.customWatts")
                } else {
                    profile_label(choice)
                },
                detail: profile_detail(choice, config, ready, is_dynamic.then_some(target_fps)),
                selected: active == choice,
                on_press: move |_: ()| pick(choice),
            }
        }
    });

    let for_game_label = match &game {
        Some(game) => t.tv(
            "overlay.profiles.useFor",
            translate_vars! { "game" => display_title(game) },
        ),
        None => t.t("overlay.profiles.useForThisGame"),
    };
    let for_game_description = t.t(if performance_settings.is_some_and(|p| !p.per_game) {
        "overlay.profiles.perGameOff"
    } else if active == ProfileChoice::Dynamic {
        "overlay.profiles.dynamicEveryStart"
    } else {
        "overlay.profiles.profileEveryStart"
    });
    let edit_label = t.t(if dynamic {
        "overlay.profiles.editCustomWatts"
    } else {
        "overlay.profiles.editCustom"
    });
    let helper_text = if needs_update {
        t.t("overlay.profiles.helperNeedsUpdate")
    } else {
        watts_backend_text(watts)
    };
    let install_label = t.t(if installing() {
        "overlay.profiles.installing"
    } else if outdated {
        "overlay.profiles.updateHelper"
    } else {
        "overlay.profiles.installHelper"
    });
    // The Custom profile's settings, shown while it is the choice or being edited.
    let show_editor = active == ProfileChoice::Custom || editing();
    let editor = profiles.filter(|_| show_editor).and_then(|profiles| {
        Some((
            profiles.get(&PowerProfileId::Custom)?.clone(),
            profiles.clone(),
        ))
    });

    rsx! {
        OverlayGroup { title: title.clone(), aside,
            div { class: "{cards_class}", role: "radiogroup", aria_label: "{title}", {cards} }

            if game_id.is_some() {
                Toggle {
                    focus_key: "overlay:profile:forGame",
                    icon: rsx! { Gauge {} },
                    label: for_game_label,
                    description: for_game_description,
                    checked: for_game,
                    on_change: set_for_game,
                }
            }

            if dynamic && active == ProfileChoice::Dynamic {
                DynamicTdpControls { target_fps, status: dynamic_status, on_target: set_target }
            }

            if show_editor {
                if let Some((config, profiles)) = editor {
                    CustomProfileEditor {
                        config,
                        profiles,
                        watts: watts.filter(|_| ready).cloned(),
                    }
                }
            } else {
                Button {
                    focus_key: "overlay:profile:edit",
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { SlidersHorizontal {} },
                    on_press: move |_: ()| {
                        editing.set(true);
                        // The button goes away with the press: focus moves on to the editor it opened.
                        let _ = dom::request_animation_frame(|_| set_focus("overlay:custom:mode"));
                    },
                    "{edit_label}"
                }
            }

            if not_installed || needs_update {
                div { class: "ov-note",
                    Zap { class: "ov-note__icon" }
                    span { class: "ov-note__text", "{helper_text}" }
                    Button {
                        focus_key: "overlay:profile:install",
                        icon: rsx! { Download {} },
                        on_press: install,
                        aria_disabled: installing(),
                        "{install_label}"
                    }
                }
            }
        }
    }
}
