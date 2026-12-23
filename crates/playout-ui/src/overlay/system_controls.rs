//! The overlay's volume and brightness: the port of overlay/SystemControls.tsx.

use std::cell::Cell;

use dioxus::prelude::*;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::types::SystemStatusVolume;

use crate::api::client::api;
use crate::components::slider::Slider;
use crate::components::toggle::Toggle;
use crate::i18n::{t, use_t};
use crate::icons::{Sun, Volume2, VolumeX};
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::system::{use_system_store, SystemStatusPatch, SYSTEM_STORE};
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-system");

/// Log a refused change and say so.
fn change_failed(what: &str, err: &ApiError, text: &str) {
    LOG.error(format_args!("{what} failed: {err}"));
    UI_STORE.toast(&t(text), Some(ToastKind::Error), None);
}

/// Volume slider with its Mute switch just below it (a controller reaches it with down: left / right move the
/// slider), the same behaviour as the Quick panel's: the slider moves at once (local patch), Windows is told when the
/// value settles; moving it unmutes.
#[component]
pub fn VolumeControl(#[props(into)] focus_key: String) -> Element {
    let volume = use_system_store(|s| s.status.as_ref().and_then(|status| status.volume.clone()));
    let t = use_t();

    let Some(volume) = volume else {
        return rsx! {};
    };
    let SystemStatusVolume { level, muted } = volume;

    let commit = move |level: f64| {
        rt::spawn_detached(async move {
            let api = api();
            // Both are sent at once, and the first to fail is said at once, without waiting for the other
            // (`Promise.all(calls).catch(..)`).
            let failed = Cell::new(false);
            let report = |result: ApiResult<()>| {
                if let Err(err) = result {
                    if !failed.replace(true) {
                        change_failed("setVolume", &err, "overlay.system.volumeFailed");
                    }
                }
            };
            futures::join!(async { report(api.set_volume(level).await) }, async {
                if muted {
                    report(api.set_muted(false).await);
                }
            });
        });
    };
    let set_mute = move |mute: bool| {
        if mute == muted {
            return;
        }
        SYSTEM_STORE.patch_status(SystemStatusPatch {
            volume: Some(Some(SystemStatusVolume { level, muted: mute })),
            ..Default::default()
        });
        rt::spawn_detached(async move {
            if let Err(err) = api().set_muted(mute).await {
                let text = if mute {
                    "overlay.system.muteFailed"
                } else {
                    "overlay.system.unmuteFailed"
                };
                change_failed("setMuted", &err, text);
            }
        });
    };
    let muted_text = t.t("overlay.system.muted");
    let volume_icon = if muted {
        rsx! { VolumeX {} }
    } else {
        rsx! { Volume2 {} }
    };

    rsx! {
        div { class: "ov-slider-row",
            Slider {
                class: "ov-slider",
                focus_key: focus_key.clone(),
                icon: volume_icon,
                label: t.t("overlay.system.volume"),
                value: level,
                on_change: move |level: f64| {
                    SYSTEM_STORE
                        .patch_status(SystemStatusPatch {
                            volume: Some(Some(SystemStatusVolume { level, muted: false })),
                            ..Default::default()
                        });
                },
                on_commit: commit,
                format_value: move |v: f64| {
                    if muted { muted_text.clone() } else { format!("{}%", (v + 0.5).floor()) }
                },
            }
            Toggle {
                class: "ov-mute",
                focus_key: "{focus_key}:mute",
                icon: rsx! { VolumeX {} },
                label: t.t("overlay.system.mute"),
                checked: muted,
                on_change: set_mute,
            }
        }
    }
}

/// Brightness slider; nothing when the screen's brightness cannot be set (an external monitor).
#[component]
pub fn BrightnessControl(#[props(into)] focus_key: String) -> Element {
    let brightness = use_system_store(|s| s.status.as_ref().and_then(|status| status.brightness));
    let t = use_t();
    let Some(brightness) = brightness else {
        return rsx! {};
    };
    rsx! {
        Slider {
            class: "ov-slider",
            focus_key,
            icon: rsx! { Sun {} },
            label: t.t("overlay.system.brightness"),
            value: brightness,
            on_change: move |percent: f64| {
                SYSTEM_STORE
                    .patch_status(SystemStatusPatch {
                        brightness: Some(Some(percent)),
                        ..Default::default()
                    });
            },
            on_commit: move |percent: f64| {
                rt::spawn_detached(async move {
                    if let Err(err) = api().set_brightness(percent).await {
                        change_failed("setBrightness", &err, "overlay.system.brightnessFailed");
                    }
                });
            },
        }
    }
}
