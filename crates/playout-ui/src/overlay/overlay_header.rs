//! The overlay panel's header: the port of overlay/OverlayHeader.tsx.

use chrono::{DateTime, Utc};
use dioxus::prelude::*;

use super::overlay_store::{use_overlay_store, OVERLAY_STORE};
use super::running_game::use_running_game;
use super::text::{fps_chip, fps_chip_title, profile_chip, watts_chip};
use super::use_polling::use_polling;
use crate::components::chip::Chip;
use crate::i18n::use_t;
use crate::icons::{Activity, Battery, BatteryCharging, Clock, Gauge, Pause, Zap};
use crate::lib::format::format_clock;
use crate::lib::library::display_title;
use crate::react::use_mount;
use crate::rt;
use crate::state::settings::use_settings_store;
use crate::state::system::use_system_store;

const CLOCK_INTERVAL_MS: u64 = 5000;
/// The live fps and watts chips: read once a second, only while the overlay is open (the header mounts with it).
const LIVE_INTERVAL_MS: u64 = 1000;

/// The clock text. The header mounts with each open (the panel is unmounted while closed), so it starts current.
fn use_clock(clock24h: bool) -> String {
    let mut now = use_signal(rt::date_now);
    use_mount(move || {
        let timer = rt::set_interval(CLOCK_INTERVAL_MS, move || now.set(rt::date_now()));
        move || rt::clear_interval(timer)
    });
    let date: DateTime<Utc> = DateTime::from_timestamp_millis(now()).unwrap_or_default();
    format_clock(date, clock24h, None)
}

/// Panel header: the tab's title, what the overlay is over, and the live fps / watts chips (each hidden while unknown)
/// before the profile / battery / clock chips.
#[component]
pub fn OverlayHeader(#[props(into)] title: String) -> Element {
    let program = use_overlay_store(|s| s.program.clone());
    let paused = use_overlay_store(|s| s.paused == Some(true));
    let performance = use_overlay_store(|s| s.performance.clone());
    let open = use_overlay_store(|s| s.open);
    let live = use_overlay_store(|s| s.live.clone());
    let settings = use_settings_store(|s| s.settings.clone());
    let battery = use_system_store(|s| s.status.as_ref().and_then(|status| status.battery.clone()))
        .filter(|battery| battery.present);
    let game = use_running_game();
    let clock = use_clock(
        settings
            .as_ref()
            .is_some_and(|settings| settings.ui.clock24h),
    );
    use_polling(
        || {
            rt::spawn_detached(OVERLAY_STORE.refresh_live());
        },
        LIVE_INTERVAL_MS,
        open,
    );
    let t = use_t();
    let fps = fps_chip(live.as_ref());
    let watts = watts_chip(live.as_ref(), performance.as_ref());
    let profile = profile_chip(
        performance.as_ref(),
        settings
            .as_ref()
            .map(|settings| &settings.performance.profiles),
        settings
            .as_ref()
            .is_none_or(|settings| settings.performance.use_watts),
    );

    let battery = battery.map(|battery| {
        let icon = if battery.charging {
            rsx! { BatteryCharging {} }
        } else {
            rsx! { Battery {} }
        };
        // `Math.round`.
        (icon, (battery.percent + 0.5).floor())
    });

    let over = match &game {
        Some(game) => Some(display_title(game).to_string()),
        None => program,
    }
    .filter(|over| !over.is_empty());
    rsx! {
        header { class: "ov-header",
            div { class: "ov-header__text",
                h2 { class: "ov-header__title", "{title}" }
                if let Some(over) = over {
                    div { class: "ov-header__over u-truncate", "{over}" }
                }
            }
            div { class: "ov-header__chips",
                if paused {
                    Chip { icon: rsx! { Pause {} }, title: t.t("overlay.header.pausedTitle"),
                        {t.t("overlay.header.paused")}
                    }
                }
                if let Some(fps) = fps {
                    Chip { icon: rsx! { Activity {} }, title: fps_chip_title(live.as_ref()), "{fps}" }
                }
                if let Some(watts) = watts {
                    Chip { icon: rsx! { Zap {} }, title: t.t("overlay.header.cpuPower"), "{watts}" }
                }
                Chip { icon: rsx! { Gauge {} }, title: t.t("overlay.header.powerProfile"), "{profile}" }
                if let Some((battery_icon, percent)) = battery {
                    Chip {
                        icon: battery_icon,
                        title: t.t("overlay.header.battery"),
                        "{percent}%"
                    }
                }
                Chip { icon: rsx! { Clock {} }, "{clock}" }
            }
        }
    }
}
