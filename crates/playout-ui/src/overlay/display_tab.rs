//! The overlay's Display tab: the port of overlay/DisplayTab.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use super::overlay_store::{use_overlay_store, OVERLAY_STORE};
use super::parts::OverlayGroup;
use super::system_controls::{BrightnessControl, VolumeControl};
use super::text::{format_hz, format_resolution, refresh_options, resolution_options, same_mode};
use crate::components::menu_item::{Menu, MenuItem};
use crate::i18n::use_t;
use crate::icons::Check;
use crate::rt;

/// `Math.round(hz)`.
fn whole_hz(hz: f64) -> i64 {
    (hz + 0.5).floor() as i64
}

/// Display tab: brightness and volume, then every refresh rate and resolution of the game's monitor.
#[component]
pub fn DisplayTab() -> Element {
    let display = use_overlay_store(|s| s.display.clone());
    let unavailable = use_overlay_store(|s| s.display_unavailable);
    let t = use_t();
    let title = match display
        .as_ref()
        .map(|display| display.name.as_str())
        .filter(|name| !name.is_empty())
    {
        Some(name) => t.tv(
            "overlay.display.screenNamed",
            translate_vars! { "name" => name },
        ),
        None => t.t("overlay.display.screen"),
    };
    let modes = display.as_ref().map(|display| {
        let current = display.current;
        (
            current,
            refresh_options(&display.modes, &current),
            resolution_options(&display.modes, &current),
        )
    });

    rsx! {
        OverlayGroup { title,
            BrightnessControl { focus_key: "overlay:display:brightness" }
            VolumeControl { focus_key: "overlay:display:volume" }
            if unavailable {
                p { class: "ov-hint", {t.t("overlay.display.cannotChange")} }
            }
        }
        if let Some((current, rates, resolutions)) = modes {
            OverlayGroup { title: t.t("overlay.display.refreshRate"),
                Menu { aria_label: t.t("overlay.display.refreshRate"),
                    for mode in rates {
                        MenuItem {
                            key: "{mode.hz}",
                            focus_key: format!("overlay:display:hz:{}", whole_hz(mode.hz)),
                            label: format_hz(mode.hz),
                            selected: whole_hz(mode.hz) == whole_hz(current.hz),
                            trailing: (whole_hz(mode.hz) == whole_hz(current.hz)).then(|| rsx! { Check {} }),
                            on_press: move |_: ()| {
                                if !same_mode(&mode, &current) {
                                    rt::spawn_detached(OVERLAY_STORE.set_display_mode(mode));
                                }
                            },
                        }
                    }
                }
            }
            OverlayGroup { title: t.t("overlay.display.resolution"),
                Menu { aria_label: t.t("overlay.display.resolution"),
                    for (mode, on) in resolutions
                        .into_iter()
                        .map(|mode| (mode, mode.width == current.width && mode.height == current.height))
                    {
                        MenuItem {
                            key: "{mode.width}x{mode.height}",
                            focus_key: format!("overlay:display:res:{}x{}", mode.width, mode.height),
                            label: format_resolution(&mode),
                            selected: on,
                            trailing: on.then(|| rsx! { Check {} }),
                            on_press: move |_: ()| {
                                if !on {
                                    rt::spawn_detached(OVERLAY_STORE.set_display_mode(mode));
                                }
                            },
                        }
                    }
                }
            }
        }
    }
}
