//! The Performance tab's quick tiles: the port of overlay/QuickTiles.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use super::extras_tiles::ExtrasTiles;
use super::option_drawer::{DrawerOption, OptionDrawer};
use super::overlay_store::{use_overlay_store, TileFilter, OVERLAY_STORE};
use super::parts::{FilterChip, OverlayGroup, QuickTile};
use super::system_controls::{BrightnessControl, VolumeControl};
use super::text::{
    format_hz, format_resolution, memory_percent, refresh_options, resolution_options, same_mode,
};
use super::use_polling::use_polling;
use crate::i18n::{use_t, T};
use crate::icons::{Battery, BatteryCharging, Cpu, Gauge, MemoryStick, Monitor, Zap};
use crate::lib::format::{format_megabytes, format_percent};
use crate::rt;
use crate::state::system::{use_system_store, SYSTEM_STORE};

/// The filter chips, labelled in the current language (built per render, never kept).
fn filters(t: &T) -> [(TileFilter, String); 5] {
    [
        (TileFilter::All, t.t("overlay.quick.filters.all")),
        (TileFilter::Display, t.t("overlay.quick.filters.display")),
        (TileFilter::Game, t.t("overlay.quick.filters.game")),
        (TileFilter::Sound, t.t("overlay.quick.filters.sound")),
        (TileFilter::System, t.t("overlay.quick.filters.system")),
    ]
}

const PERF_INTERVAL_MS: u64 = 2000;

/// The Performance tab's filter chips and the tiles they show.
#[component]
pub fn QuickTiles(active: bool) -> Element {
    let filter = use_overlay_store(|s| s.filter);
    let t = use_t();
    let show = |group: TileFilter| filter == TileFilter::All || filter == group;
    rsx! {
        OverlayGroup { title: t.t("overlay.quick.title"),
            div {
                class: "ov-chips",
                role: "toolbar",
                aria_label: t.t("overlay.quick.show"),
                for (id , label) in filters(&t) {
                    FilterChip {
                        key: "{id}",
                        focus_key: "overlay:filter:{id}",
                        label,
                        selected: filter == id,
                        on_press: move |_: ()| OVERLAY_STORE.set_filter(id),
                    }
                }
            }
            if show(TileFilter::Display) {
                DisplayTiles {}
            }
            if show(TileFilter::Game) {
                ExtrasTiles {}
            }
            if show(TileFilter::Sound) {
                VolumeControl { focus_key: "overlay:tile:volume" }
            }
            if show(TileFilter::System) {
                SystemTiles { polling: active }
            }
        }
    }
}

/// Which of the display's drawers is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayDrawer {
    Hz,
    Resolution,
}

impl DisplayDrawer {
    const fn as_str(self) -> &'static str {
        match self {
            DisplayDrawer::Hz => "hz",
            DisplayDrawer::Resolution => "resolution",
        }
    }
}

/// Brightness, then the refresh rate and resolution tiles that open a drawer of the monitor's modes.
#[component]
fn DisplayTiles() -> Element {
    let display = use_overlay_store(|s| s.display.clone());
    let mut drawer = use_signal(|| None::<DisplayDrawer>);
    let t = use_t();

    // The current mode and, while a drawer is open, what it lists.
    let current = display.as_ref().map(|display| display.current);
    let open = drawer().zip(display.as_ref()).map(|(drawer, display)| {
        let current = display.current;
        let hz = drawer == DisplayDrawer::Hz;
        let modes = if hz {
            refresh_options(&display.modes, &current)
        } else {
            resolution_options(&display.modes, &current)
        };
        let options: Vec<DrawerOption> = modes
            .iter()
            .enumerate()
            .map(|(i, mode)| DrawerOption {
                key: i.to_string(),
                label: if hz {
                    format_hz(mode.hz)
                } else {
                    format_resolution(mode)
                },
                detail: None,
                selected: if hz {
                    (mode.hz + 0.5).floor() == (current.hz + 0.5).floor()
                } else {
                    mode.width == current.width && mode.height == current.height
                },
            })
            .collect();
        (drawer, current, modes, options)
    });

    rsx! {
        BrightnessControl { focus_key: "overlay:tile:brightness" }
        if let Some(current) = current {
            div { class: "ov-tiles",
                QuickTile {
                    focus_key: "overlay:tile:hz",
                    icon: rsx! { Gauge {} },
                    label: t.t("overlay.display.refreshRate"),
                    value: format_hz(current.hz),
                    on_press: move |_: ()| drawer.set(Some(DisplayDrawer::Hz)),
                }
                QuickTile {
                    focus_key: "overlay:tile:resolution",
                    icon: rsx! { Monitor {} },
                    label: t.t("overlay.display.resolution"),
                    value: format_resolution(&current),
                    on_press: move |_: ()| drawer.set(Some(DisplayDrawer::Resolution)),
                }
            }
        }
        if let Some((kind, current, modes, options)) = open {
            OptionDrawer {
                focus_key: format!("overlay:drawer:{}", kind.as_str()),
                title: match kind {
                    DisplayDrawer::Hz => t.t("overlay.display.refreshRate"),
                    DisplayDrawer::Resolution => t.t("overlay.display.resolution"),
                },
                options,
                on_select: move |key: String| {
                    let mode = key.parse::<usize>().ok().and_then(|i| modes.get(i).copied());
                    if let Some(mode) = mode.filter(|mode| !same_mode(mode, &current)) {
                        rt::spawn_detached(OVERLAY_STORE.set_display_mode(mode));
                    }
                },
                on_close: move |_: ()| drawer.set(None),
            }
        }
    }
}

/// CPU, GPU and memory use (polled while shown) and the battery.
#[component]
fn SystemTiles(polling: bool) -> Element {
    let perf = use_system_store(|s| s.perf.clone());
    let battery = use_system_store(|s| s.status.as_ref().and_then(|status| status.battery.clone()));
    use_polling(
        || {
            rt::spawn_detached(SYSTEM_STORE.refresh_perf());
        },
        PERF_INTERVAL_MS,
        polling,
    );
    let t = use_t();

    let perf = perf.as_ref();
    let cpu = perf.and_then(|perf| perf.cpu_percent);
    let gpu = perf.and_then(|perf| perf.gpu_percent);
    let memory = memory_percent(perf);
    let memory_detail = perf
        .filter(|perf| perf.memory_used_mb.is_some())
        .map(|perf| {
            t.tv(
                "overlay.quick.memoryDetail",
                translate_vars! {
                    "used" => format_megabytes(perf.memory_used_mb),
                    "total" => format_megabytes(perf.memory_total_mb),
                },
            )
        });
    let battery = battery.filter(|battery| battery.present);
    let battery_icon = match &battery {
        None => rsx! { Zap {} },
        Some(battery) if battery.charging => rsx! { BatteryCharging {} },
        Some(_) => rsx! { Battery {} },
    };
    let battery_value = match &battery {
        Some(battery) => format!("{}%", (battery.percent + 0.5).floor()),
        None => t.t("overlay.quick.pluggedIn"),
    };
    let battery_detail = battery.as_ref().map(|battery| {
        t.t(if battery.charging {
            "overlay.quick.charging"
        } else {
            "overlay.quick.onBattery"
        })
    });

    rsx! {
        div { class: "ov-tiles",
            QuickTile {
                focus_key: "overlay:tile:cpu",
                icon: rsx! { Cpu {} },
                label: t.t("overlay.quick.cpu"),
                value: format_percent(cpu),
                meter: cpu,
            }
            if gpu.is_some() {
                QuickTile {
                    focus_key: "overlay:tile:gpu",
                    icon: rsx! { Gauge {} },
                    label: t.t("overlay.quick.gpu"),
                    value: format_percent(gpu),
                    meter: gpu,
                }
            }
            QuickTile {
                focus_key: "overlay:tile:ram",
                icon: rsx! { MemoryStick {} },
                label: t.t("overlay.quick.memory"),
                value: format_percent(memory),
                detail: memory_detail,
                meter: memory,
            }
            QuickTile {
                focus_key: "overlay:tile:battery",
                icon: battery_icon,
                label: t.t("overlay.quick.battery"),
                value: battery_value,
                detail: battery_detail,
                meter: battery.map(|battery| battery.percent),
            }
        }
    }
}
