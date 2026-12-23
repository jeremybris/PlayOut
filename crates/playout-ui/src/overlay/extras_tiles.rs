//! The Performance tab's Game tiles: the port of overlay/ExtrasTiles.tsx.

use dioxus::prelude::*;
use playout_shared::overlay_extras::{PerfOverlayLevel, PERF_OVERLAY_LEVELS};

use super::option_drawer::{DrawerOption, OptionDrawer};
use super::overlay_store::{use_overlay_store, OVERLAY_STORE};
use super::parts::QuickTile;
use super::text::{
    cpu_boost_detail, endurance_detail, endurance_value, format_frame_limit, frame_limit_detail,
    perf_overlay_detail, perf_overlay_label, sync_detail,
};
use super::use_polling::use_polling;
use crate::i18n::use_t;
use crate::icons::{BatteryCharging, Layers, RefreshCw, Rocket, SunMedium, Timer};
use crate::react::{use_force_update, use_ref};
use crate::rt;

/// While the Game tiles' state could not be read: how often it is asked again, ms.
const EXTRAS_RETRY_MS: u64 = 3_000;

/// The drawers the tiles open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawer {
    FpsLimit,
    PerfOverlay,
    Endurance,
}

/// The Game group's tiles (docs/home-overlay.md, "Overlay extras"): the frame rate limit and "Sync FPS + refresh"
/// (RivaTuner's per-game profile), the performance overlay RivaTuner draws, Windows' Auto HDR and the CPU boost of the
/// profile in effect, and Intel's Endurance Gaming when the Intel graphics driver offers it. A tile that cannot act now
/// is dimmed and says why in its detail line.
#[component]
pub fn ExtrasTiles() -> Element {
    let extras = use_overlay_store(|s| s.extras.clone());
    let endurance = use_overlay_store(|s| {
        s.intel
            .as_ref()
            .and_then(|intel| intel.endurance_gaming.clone())
    })
    .filter(|endurance| endurance.absent != Some(true));
    let extras_unavailable = use_overlay_store(|s| s.extras_unavailable);
    let open = use_overlay_store(|s| s.open);
    // PORT-NOTE: the original's `drawer` state was also reset while rendering, which a signal must not be: it is a
    // ref here, and opening or closing a drawer asks for the render.
    let mut drawer = use_ref(|| None::<Drawer>);
    let force_update = use_force_update();
    let set_drawer = use_callback(move |next: Option<Drawer>| {
        drawer.set(next);
        force_update();
    });
    let t = use_t();
    let on_off = |on: bool| {
        if on {
            t.t("overlay.on")
        } else {
            t.t("overlay.off")
        }
    };

    // Not read yet (or the read failed): asked again every few seconds while the group shows.
    use_polling(
        || {
            rt::spawn_detached(OVERLAY_STORE.refresh_extras());
        },
        EXTRAS_RETRY_MS,
        open && extras.is_none(),
    );

    // A drawer whose tile just became unavailable (the game exited, RivaTuner stopped) closes: it would offer a choice
    // the tile says cannot be made.
    let can_open = |drawer: &Drawer| match drawer {
        Drawer::FpsLimit => extras
            .as_ref()
            .is_some_and(|extras| extras.rtss_tiles && extras.frame_limit.available),
        Drawer::PerfOverlay => extras
            .as_ref()
            .is_some_and(|extras| extras.osd_tile && extras.perf_overlay.available),
        Drawer::Endurance => endurance
            .as_ref()
            .is_some_and(|endurance| endurance.supported && !endurance.options.is_empty()),
    };
    let wanted = *drawer.peek();
    let shown = wanted.filter(can_open);
    // Reset while rendering, so it does not open again when the tile comes back.
    if wanted.is_some() && shown.is_none() {
        drawer.set(None);
    }

    let Some(extras) = &extras else {
        return rsx! {
            div { class: "ov-hint",
                if extras_unavailable {
                    {t.t("overlay.extras.unavailable")}
                } else {
                    {t.t("overlay.extras.checking")}
                }
            }
        };
    };

    let frame_limit = &extras.frame_limit;
    let sync = &extras.sync;
    let perf_overlay = &extras.perf_overlay;
    let auto_hdr = &extras.auto_hdr;
    let cpu_boost = &extras.cpu_boost;
    let sync_on = sync.enabled;
    let hdr_on = auto_hdr.enabled == Some(true);
    let boost_on = cpu_boost.enabled;
    let perf_overlay_line = if !perf_overlay.available {
        perf_overlay.reason.clone()
    } else if perf_overlay.drawing {
        Some(t.t("overlay.extras.perfOverlay.showing"))
    } else if perf_overlay.level != PerfOverlayLevel::Off {
        Some(t.t("overlay.extras.perfOverlay.showsInGames"))
    } else {
        Some(t.t("overlay.extras.perfOverlay.drawnBy"))
    };
    let auto_hdr_line = if auto_hdr.available {
        Some(auto_hdr.note.clone())
    } else {
        auto_hdr.reason.clone()
    };
    let clash = extras.clash.clone().filter(|clash| !clash.is_empty());
    let drawer = match shown {
        None => None,
        Some(Drawer::FpsLimit) => Some(rsx! {
            OptionDrawer {
                focus_key: "overlay:drawer:fpsLimit",
                title: t.t("overlay.extras.frameLimit.label"),
                options: frame_limit
                    .options
                    .iter()
                    .map(|&fps| DrawerOption {
                        key: fps.to_string(),
                        label: format_frame_limit(fps),
                        detail: if fps == 0 {
                            Some(t.t("overlay.extras.frameLimit.unlimited"))
                        } else if sync_on && fps == frame_limit.fps {
                            Some(t.t("overlay.extras.frameLimit.nowFollows"))
                        } else {
                            None
                        },
                        // While synced nothing is checked: any pick (even the display's rate) is an explicit choice
                        // that turns sync off and sticks for this game.
                        selected: !sync_on && fps == frame_limit.fps,
                    })
                    .collect::<Vec<_>>(),
                on_select: move |key: String| {
                    if let Ok(fps) = key.parse::<i64>() {
                        rt::spawn_detached(OVERLAY_STORE.set_frame_limit(fps));
                    }
                },
                on_close: move |_: ()| set_drawer.call(None),
            }
        }),
        Some(Drawer::PerfOverlay) => Some(rsx! {
            OptionDrawer {
                focus_key: "overlay:drawer:perfOverlay",
                title: t.t("overlay.extras.perfOverlay.label"),
                options: PERF_OVERLAY_LEVELS
                    .iter()
                    .map(|&level| DrawerOption {
                        key: level.as_u8().to_string(),
                        label: perf_overlay_label(level),
                        detail: perf_overlay_detail(level),
                        selected: level == perf_overlay.level,
                    })
                    .collect::<Vec<_>>(),
                on_select: move |key: String| {
                    if let Some(level) = key.parse::<u8>().ok().and_then(PerfOverlayLevel::from_u8) {
                        rt::spawn_detached(OVERLAY_STORE.set_perf_overlay_level(level));
                    }
                },
                on_close: move |_: ()| set_drawer.call(None),
            }
        }),
        Some(Drawer::Endurance) => endurance.as_ref().map(|endurance| {
            rsx! {
                OptionDrawer {
                    focus_key: "overlay:drawer:endurance",
                    title: t.t("overlay.extras.endurance.label"),
                    options: endurance
                        .options
                        .iter()
                        .map(|o| DrawerOption {
                            key: o.key.clone(),
                            label: o.label.clone(),
                            detail: None,
                            selected: Some(&o.key) == endurance.value.as_ref(),
                        })
                        .collect::<Vec<_>>(),
                    on_select: move |key: String| {
                        rt::spawn_detached(OVERLAY_STORE.set_endurance_gaming(key));
                    },
                    on_close: move |_: ()| set_drawer.call(None),
                }
            }
        }),
    };
    // The RivaTuner tiles are offered only after their in-game check (shared overlay_extras RTSS_TILES_VERIFIED for
    // the frame limit and sync, RTSS_OSD_VERIFIED for the performance overlay).
    rsx! {
        div { class: "ov-tiles ov-tiles--wrap",
            if extras.rtss_tiles {
                QuickTile {
                    focus_key: "overlay:tile:fpsLimit",
                    icon: rsx! { Timer {} },
                    label: t.t("overlay.extras.frameLimit.label"),
                    value: format_frame_limit(frame_limit.fps),
                    detail: frame_limit_detail(extras),
                    disabled: !frame_limit.available,
                    on_press: move |_: ()| set_drawer.call(Some(Drawer::FpsLimit)),
                }
                QuickTile {
                    focus_key: "overlay:tile:fpsSync",
                    icon: rsx! { RefreshCw {} },
                    label: t.t("overlay.extras.sync.label"),
                    value: on_off(sync_on),
                    detail: sync_detail(sync),
                    toggled: Some(sync_on),
                    disabled: !sync.available,
                    on_press: move |_: ()| {
                        rt::spawn_detached(OVERLAY_STORE.set_frame_limit_sync(!sync_on));
                    },
                }
            }
            if extras.osd_tile {
                QuickTile {
                    focus_key: "overlay:tile:perfOverlay",
                    icon: rsx! { Layers {} },
                    label: t.t("overlay.extras.perfOverlay.label"),
                    value: perf_overlay_label(perf_overlay.level),
                    detail: perf_overlay_line,
                    disabled: !perf_overlay.available,
                    on_press: move |_: ()| set_drawer.call(Some(Drawer::PerfOverlay)),
                }
            }
            QuickTile {
                focus_key: "overlay:tile:autoHdr",
                icon: rsx! { SunMedium {} },
                label: t.t("overlay.extras.autoHdr.label"),
                value: on_off(hdr_on),
                detail: auto_hdr_line,
                toggled: Some(hdr_on),
                disabled: !auto_hdr.available,
                on_press: move |_: ()| {
                    rt::spawn_detached(OVERLAY_STORE.set_auto_hdr(!hdr_on));
                },
            }
            QuickTile {
                focus_key: "overlay:tile:cpuBoost",
                icon: rsx! { Rocket {} },
                label: t.t("overlay.extras.cpuBoost.label"),
                value: on_off(boost_on),
                detail: cpu_boost_detail(cpu_boost),
                toggled: Some(boost_on),
                disabled: !cpu_boost.available,
                on_press: move |_: ()| {
                    rt::spawn_detached(OVERLAY_STORE.set_cpu_boost(!boost_on));
                },
            }
            if let Some(endurance) = &endurance {
                QuickTile {
                    focus_key: "overlay:tile:endurance",
                    icon: rsx! { BatteryCharging {} },
                    label: t.t("overlay.extras.endurance.label"),
                    value: endurance_value(endurance),
                    detail: endurance_detail(endurance),
                    disabled: !endurance.supported || endurance.options.is_empty(),
                    on_press: move |_: ()| set_drawer.call(Some(Drawer::Endurance)),
                }
            }
        }
        if let Some(clash) = clash {
            p { class: "ov-clash", "{clash}" }
        }
        {drawer}
    }
}
