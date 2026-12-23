//! The overlay's Settings tab: the port of overlay/SettingsTab.tsx.

use dioxus::prelude::*;
use playout_shared::types::{
    MusicSettingsGameStart, MusicSettingsPatch, PerformanceSettingsDynamic,
    PerformanceSettingsPatch, SettingsPatch, UiSettingsPatch,
};

use super::options::{default_profile_options, game_start_options, target_fps_options};
use super::overlay_store::use_overlay_store;
use super::parts::OverlayGroup;
use super::text::{dynamic_available, effective_default_profile, ProfileChoice};
use crate::api::client::api;
use crate::components::button::Button;
use crate::components::select_field::SelectField;
use crate::components::slider::Slider;
use crate::components::toggle::Toggle;
use crate::i18n::use_t;
use crate::icons::{Gamepad2, Gauge, Home, ListMusic, Music, Sparkles, Target, VolumeX, Zap};
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::settings::{use_settings_store, SETTINGS_STORE};

const LOG: Log = create_log("overlay-settings");

/// `void update(patch)`.
fn update(patch: SettingsPatch) {
    // Called now, so the store shows the patch at once; only the save itself takes time.
    let saving = SETTINGS_STORE.update(patch);
    rt::spawn_detached(async move {
        saving.await;
    });
}

fn update_performance(performance: PerformanceSettingsPatch) {
    update(SettingsPatch {
        performance: Some(performance),
        ..Default::default()
    });
}

fn update_music(music: MusicSettingsPatch) {
    update(SettingsPatch {
        music: Some(music),
        ..Default::default()
    });
}

/// Settings tab: the overlay's own settings; everything else is in PlayOut's Settings.
#[component]
pub fn SettingsTab() -> Element {
    let settings = use_settings_store(|s| s.settings.clone());
    let helper = use_overlay_store(|s| s.performance.as_ref().and_then(|p| p.helper));
    let t = use_t();
    let Some(settings) = settings else {
        return rsx! {};
    };
    let performance = &settings.performance;
    let music = &settings.music;
    let dynamic = dynamic_available(helper);
    let target_fps = performance.dynamic.target_fps;
    let dynamic_settings = performance.dynamic.clone();
    let music_muted = music.muted;
    let muted_text = t.t("overlay.system.muted");

    rsx! {
        OverlayGroup { title: t.t("overlay.settings.power"),
            SelectField {
                focus_key: "overlay:settings:defaultProfile".to_string(),
                icon: rsx! { Gauge {} },
                label: t.t("overlay.settings.outsideGames"),
                value: effective_default_profile(performance.default_profile, helper),
                options: default_profile_options(helper),
                on_change: move |default_profile: ProfileChoice| {
                    update_performance(PerformanceSettingsPatch {
                        default_profile: Some(default_profile.into()),
                        ..Default::default()
                    });
                },
            }
            if dynamic {
                SelectField {
                    focus_key: "overlay:settings:targetFps".to_string(),
                    icon: rsx! { Target {} },
                    label: t.t("overlay.settings.dynamicTarget"),
                    value: target_fps.to_string(),
                    options: target_fps_options(Some(target_fps)),
                    on_change: move |v: String| {
                        // Every option is a whole number written out (target_fps_options).
                        let Ok(target_fps) = v.parse::<i64>() else {
                            return;
                        };
                        update_performance(PerformanceSettingsPatch {
                            dynamic: Some(PerformanceSettingsDynamic {
                                target_fps,
                                ..dynamic_settings.clone()
                            }),
                            ..Default::default()
                        });
                    },
                }
            }
            Toggle {
                focus_key: "overlay:settings:perGame",
                icon: rsx! { Gamepad2 {} },
                label: t.t("overlay.settings.perGame"),
                checked: performance.per_game,
                on_change: move |per_game: bool| {
                    update_performance(PerformanceSettingsPatch {
                        per_game: Some(per_game),
                        ..Default::default()
                    });
                },
            }
            Toggle {
                focus_key: "overlay:settings:useWatts",
                icon: rsx! { Zap {} },
                label: t.t("overlay.settings.setWatts.label"),
                description: t.t("overlay.settings.setWatts.description"),
                checked: performance.use_watts,
                on_change: move |use_watts: bool| {
                    update_performance(PerformanceSettingsPatch {
                        use_watts: Some(use_watts),
                        ..Default::default()
                    });
                },
            }
        }
        OverlayGroup { title: t.t("overlay.settings.music"),
            SelectField {
                focus_key: "overlay:settings:gameStart".to_string(),
                icon: rsx! { ListMusic {} },
                label: t.t("overlay.settings.gameStart"),
                value: music.game_start,
                options: game_start_options(),
                on_change: move |game_start: MusicSettingsGameStart| {
                    update_music(MusicSettingsPatch {
                        game_start: Some(game_start),
                        ..Default::default()
                    });
                },
            }
            Slider {
                class: "ov-slider",
                focus_key: "overlay:settings:musicVolume",
                icon: rsx! { Music {} },
                label: t.t("overlay.settings.musicVolume"),
                value: (music.volume * 100.0 + 0.5).floor(),
                step: 5.0,
                format_value: move |v: f64| {
                    if music_muted {
                        muted_text.clone()
                    } else {
                        format!("{}%", (v + 0.5).floor())
                    }
                },
                // Moving the volume unmutes the music, as the system volume does.
                on_change: move |v: f64| {
                    update_music(MusicSettingsPatch {
                        volume: Some(v / 100.0),
                        muted: Some(false),
                        ..Default::default()
                    });
                },
            }
            // Just below the volume, so a controller reaches it with down (left / right move the slider).
            Toggle {
                class: "ov-mute",
                focus_key: "overlay:settings:musicMute",
                icon: rsx! { VolumeX {} },
                label: t.t("overlay.settings.mute"),
                checked: music.muted,
                on_change: move |muted: bool| {
                    update_music(MusicSettingsPatch {
                        muted: Some(muted),
                        ..Default::default()
                    });
                },
            }
        }
        OverlayGroup { title: t.t("overlay.settings.look"),
            Toggle {
                focus_key: "overlay:settings:animations",
                icon: rsx! { Sparkles {} },
                label: t.t("overlay.settings.animations"),
                checked: settings.ui.animations,
                on_change: move |animations: bool| {
                    update(SettingsPatch {
                        ui: Some(UiSettingsPatch {
                            animations: Some(animations),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                },
            }
        }
        p { class: "ov-hint", {t.t("overlay.settings.hint")} }
        Button {
            focus_key: "overlay:settings:playout",
            icon: rsx! { Home {} },
            on_press: move |_: ()| {
                rt::spawn_detached(async {
                    // The original left a refusal to the window's unhandled-rejection log.
                    if let Err(err) = api().show_play_out().await {
                        LOG.error(format_args!("showPlayOut failed: {err}"));
                    }
                });
            },
            {t.t("overlay.settings.openPlayOut")}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::settings::current_settings;
    use crate::testing::ui_test;

    #[test]
    fn a_change_shows_at_once_while_it_is_being_saved() {
        ui_test(async {
            let before = current_settings().performance.per_game;
            update_performance(PerformanceSettingsPatch {
                per_game: Some(!before),
                ..Default::default()
            });
            // Nothing awaited: the switch must not wait for the task that saves.
            assert_eq!(current_settings().performance.per_game, !before);
        });
    }
}
