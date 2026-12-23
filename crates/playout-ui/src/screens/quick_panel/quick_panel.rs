//! The quick panel: the port of screens/QuickPanel/QuickPanel.tsx.

use chrono::{DateTime, Local};
use dioxus::prelude::*;
use futures::stream::{FuturesUnordered, StreamExt};
use playout_shared::api::ApiError;
use playout_shared::translate_vars;
use playout_shared::types::{
    PowerAction, PowerMode, SystemStatus, SystemStatusNetworkKind, SystemStatusVolume,
    WindowsSettingsPage,
};

use super::clock_date::format_clock_date;
use super::power_menu::PowerMenu;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::download_queue_list::DownloadQueueList;
use crate::components::icon_button::IconButton;
use crate::components::modal::{Modal, ModalSize};
use crate::components::slider::Slider;
use crate::components::stat::Stat;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{t, use_t, T};
use crate::icons::{
    Battery, BatteryCharging, BatteryWarning, Bluetooth, BluetoothOff, Cable, Gamepad2, Monitor,
    Sun, Volume2, VolumeX, Wifi, WifiOff, Zap,
};
use crate::lib::focus_keys::download_queue_safe_focus_key;
use crate::lib::format::intl::js_round;
use crate::lib::format::{format_clock, format_megabytes, format_percent};
use crate::lib::host::{host, IS_ANDROID};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::react::{set_if_changed, use_effect_with, use_mount};
use crate::rt;
use crate::state::install_queue::use_install_queue_store;
use crate::state::library::use_library_store;
use crate::state::settings::use_settings_store;
use crate::state::system::{use_system_store, SystemStatusPatch, SYSTEM_STORE};
use crate::state::ui::{QuickpanelFocus, ToastKind, UI_STORE};

const LOG: Log = create_log("quickpanel");
const PERF_INTERVAL_MS: u64 = 2000;
const CLOCK_INTERVAL_MS: u64 = 1000;

struct PowerModeButton {
    value: PowerMode,
    label: String,
}

/// The power mode buttons, in the language shown (built per render: a constant would keep the language it loaded in).
fn power_modes(t: &T) -> Vec<PowerModeButton> {
    vec![
        PowerModeButton {
            value: PowerMode::Efficiency,
            label: t.t("quickPanel.powerMode.efficiency"),
        },
        PowerModeButton {
            value: PowerMode::Balanced,
            label: t.t("quickPanel.powerMode.balanced"),
        },
        PowerModeButton {
            value: PowerMode::Performance,
            label: t.t("quickPanel.powerMode.performance"),
        },
    ]
}

struct Shortcut {
    page: WindowsSettingsPage,
    label: String,
    icon: Element,
}

/// The Windows settings shortcuts, as power_modes.
fn shortcuts(t: &T) -> Vec<Shortcut> {
    vec![
        Shortcut {
            page: WindowsSettingsPage::Bluetooth,
            label: t.t("quickPanel.windowsSettings.bluetooth"),
            icon: rsx! { Bluetooth {} },
        },
        Shortcut {
            page: WindowsSettingsPage::Wifi,
            label: t.t("quickPanel.windowsSettings.wifi"),
            icon: rsx! { Wifi {} },
        },
        Shortcut {
            page: WindowsSettingsPage::Sound,
            label: t.t("quickPanel.windowsSettings.sound"),
            icon: rsx! { Volume2 {} },
        },
        Shortcut {
            page: WindowsSettingsPage::Display,
            label: t.t("quickPanel.windowsSettings.display"),
            icon: rsx! { Monitor {} },
        },
        Shortcut {
            page: WindowsSettingsPage::Power,
            label: t.t("quickPanel.windowsSettings.power"),
            icon: rsx! { Zap {} },
        },
        Shortcut {
            page: WindowsSettingsPage::Gamepad,
            label: t.t("quickPanel.windowsSettings.gamepad"),
            icon: rsx! { Gamepad2 {} },
        },
    ]
}

#[derive(Props, Clone, PartialEq)]
pub struct QuickPanelProps {
    /// Downloads: focus the install queue's list on open (the system bar's Downloads item); default the tiles.
    #[props(default)]
    pub focus: Option<QuickpanelFocus>,
    pub on_close: EventHandler<()>,
}

/// The install queue's list in the panel.
const DOWNLOADS_KEY: &str = "quickpanel:downloads";

#[derive(Debug, Clone, PartialEq)]
struct ClockText {
    clock24h: bool,
    time: String,
    date: String,
}

fn clock_text(clock24h: bool) -> ClockText {
    let now: DateTime<Local> = DateTime::from_timestamp_millis(rt::date_now())
        .unwrap_or_default()
        .with_timezone(&Local);
    ClockText {
        clock24h,
        time: format_clock(now, clock24h, None),
        date: format_clock_date(now.date_naive(), None),
    }
}

/// Wall clock + date, re-rendered only when the text changes.
fn use_clock(clock24h: bool) -> ClockText {
    let mut value = use_signal(|| clock_text(clock24h));
    use_effect_with(clock24h, move |&clock24h| {
        let timer = rt::set_interval(CLOCK_INTERVAL_MS, move || {
            set_if_changed(&mut value, clock_text(clock24h));
        });
        move || rt::clear_interval(timer)
    });
    let current = value();
    if current.clock24h == clock24h {
        current
    } else {
        // A clock-format change shows the new format straight away (the interval would lag 1 s).
        // PORT-NOTE: the original set its state during the render, which a signal must not do.
        clock_text(clock24h)
    }
}

/// What a status tile shows.
struct TileInfo {
    icon: Element,
    value: String,
    detail: String,
}

fn battery_info(status: Option<&SystemStatus>, t: &T) -> TileInfo {
    let battery = status
        .and_then(|status| status.battery.as_ref())
        .filter(|battery| battery.present);
    let Some(battery) = battery else {
        return TileInfo {
            icon: rsx! { Zap {} },
            value: t.t("quickPanel.battery.pluggedIn"),
            detail: t.t("quickPanel.battery.noBattery"),
        };
    };
    let icon = if battery.charging {
        rsx! { BatteryCharging {} }
    } else if battery.percent <= 10.0 {
        rsx! { BatteryWarning {} }
    } else {
        rsx! { Battery {} }
    };
    TileInfo {
        icon,
        value: format!("{}%", js_round(battery.percent)),
        detail: if battery.charging {
            t.t("quickPanel.battery.charging")
        } else {
            t.t("quickPanel.battery.onBattery")
        },
    }
}

fn network_info(status: Option<&SystemStatus>, t: &T) -> TileInfo {
    let network = status
        .map(|status| &status.network)
        .filter(|network| network.connected && network.kind != SystemStatusNetworkKind::None);
    let Some(network) = network else {
        return TileInfo {
            icon: rsx! { WifiOff {} },
            value: t.t("quickPanel.network.offline"),
            detail: t.t("quickPanel.network.noNetwork"),
        };
    };
    if network.kind == SystemStatusNetworkKind::Ethernet {
        return TileInfo {
            icon: rsx! { Cable {} },
            value: t.t("quickPanel.network.ethernet"),
            detail: t.t("quickPanel.network.wired"),
        };
    }
    TileInfo {
        icon: rsx! { Wifi {} },
        value: network
            .ssid
            .clone()
            .unwrap_or_else(|| t.t("quickPanel.network.wifi")),
        detail: if network.signal.is_some() {
            t.tv(
                "quickPanel.network.signal",
                translate_vars! { "percent" => format_percent(network.signal) },
            )
        } else {
            t.t("quickPanel.network.wifi")
        },
    }
}

fn bluetooth_info(status: Option<&SystemStatus>, t: &T) -> TileInfo {
    let bluetooth = status
        .map(|status| &status.bluetooth)
        .filter(|bluetooth| bluetooth.available);
    let Some(bluetooth) = bluetooth else {
        return TileInfo {
            icon: rsx! { BluetoothOff {} },
            value: t.t("quickPanel.bluetooth.unavailable"),
            detail: t.t("quickPanel.bluetooth.noAdapter"),
        };
    };
    TileInfo {
        icon: if bluetooth.on {
            rsx! { Bluetooth {} }
        } else {
            rsx! { BluetoothOff {} }
        },
        value: if bluetooth.on {
            t.t("quickPanel.bluetooth.on")
        } else {
            t.t("quickPanel.bluetooth.off")
        },
        detail: t.t("quickPanel.bluetooth.name"),
    }
}

/// Focusable status tile (battery / network / Bluetooth) that opens the matching Windows settings page.
#[component]
fn Tile(
    #[props(into)] focus_key: String,
    icon: Element,
    value: String,
    detail: String,
    on_press: EventHandler<()>,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        ..Default::default()
    });
    let label = t.tv(
        "quickPanel.tileLabel",
        translate_vars! { "detail" => &detail, "value" => &value },
    );
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "qp-tile",
            aria_label: label,
            title: "{detail}",
            ..control.props,
            span { class: "qp-tile__icon", {icon} }
            span { class: "qp-tile__value u-truncate", "{value}" }
            span { class: "qp-tile__detail u-truncate", "{detail}" }
        }
    }
}

/// Log a refused change and say so, in the language shown by then.
fn change_failed(what: &str, err: &ApiError, text: &str) {
    LOG.error(format_args!("{what} failed: {err}"));
    UI_STORE.toast(&t(text), Some(ToastKind::Error), None);
}

fn open_windows(page: WindowsSettingsPage) {
    // A system without settings pages to open (Linux): the tiles only show their value.
    if !host().os_settings {
        return;
    }
    rt::spawn_detached(async move {
        if let Err(err) = api().open_windows_settings(page).await {
            change_failed(
                &format!("openWindowsSettings({page})"),
                &err,
                "quickPanel.errors.windowsSettings",
            );
        }
    });
}

/// `muted`: whether the sound was off before, which moving the slider ends.
fn commit_volume(level: f64, muted: bool) {
    rt::spawn_detached(async move {
        let api = api();
        // Both are sent at once, and the first failure is told right away (`Promise.all`); the other call still runs to
        // its end, and a second failure stays silent.
        let mut calls = FuturesUnordered::new();
        calls.push(api.set_volume(level));
        if muted {
            calls.push(api.set_muted(false));
        }
        let mut told = false;
        while let Some(result) = calls.next().await {
            if let Err(err) = result {
                if !told {
                    told = true;
                    change_failed("setVolume", &err, "quickPanel.errors.volume");
                }
            }
        }
    });
}

fn toggle_mute(volume: &SystemStatusVolume) {
    let muted = !volume.muted;
    SYSTEM_STORE.patch_status(SystemStatusPatch {
        volume: Some(Some(SystemStatusVolume {
            level: volume.level,
            muted,
        })),
        ..Default::default()
    });
    rt::spawn_detached(async move {
        if let Err(err) = api().set_muted(muted).await {
            let text = if muted {
                "quickPanel.errors.mute"
            } else {
                "quickPanel.errors.unmute"
            };
            change_failed("setMuted", &err, text);
        }
    });
}

fn commit_brightness(percent: f64) {
    rt::spawn_detached(async move {
        if let Err(err) = api().set_brightness(percent).await {
            change_failed("setBrightness", &err, "quickPanel.errors.brightness");
        }
    });
}

fn set_mode(mode: PowerMode, current: Option<PowerMode>) {
    if current == Some(mode) {
        return;
    }
    SYSTEM_STORE.patch_status(SystemStatusPatch {
        power_mode: Some(Some(mode)),
        ..Default::default()
    });
    rt::spawn_detached(async move {
        if let Err(err) = api().set_power_mode(mode).await {
            change_failed("setPowerMode", &err, "quickPanel.errors.powerMode");
        }
    });
}

fn volume_icon(muted: bool) -> Element {
    if muted {
        rsx! { VolumeX {} }
    } else {
        rsx! { Volume2 {} }
    }
}

/// Quick panel under the system bar: clock, the install queue (while a game downloads or waits), battery / network /
/// Bluetooth tiles, volume and brightness, power mode, live CPU / memory / GPU, Windows settings shortcuts and the power
/// menu.
#[component]
pub fn QuickPanel(props: QuickPanelProps) -> Element {
    let QuickPanelProps { focus, on_close } = props;
    let t = use_t();
    let status = use_system_store(|s| s.status.clone());
    let running = use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let perf = use_system_store(|s| s.perf.clone());
    let running_title =
        use_library_store(move |s| s.by_id.get(running.as_deref()?).map(display_title));
    let clock24h = use_settings_store(|s| {
        s.settings
            .as_deref()
            .is_some_and(|settings| settings.ui.clock24h)
    });
    let clock = use_clock(clock24h);
    let downloads = use_install_queue_store(|s| !s.entries.is_empty());
    let downloads_focus_key =
        use_install_queue_store(|s| download_queue_safe_focus_key(DOWNLOADS_KEY, &s.entries));

    use_mount(|| {
        rt::spawn_detached(SYSTEM_STORE.refresh_perf());
        let timer = rt::set_interval(PERF_INTERVAL_MS, || {
            rt::spawn_detached(SYSTEM_STORE.refresh_perf());
        });
        move || rt::clear_interval(timer)
    });

    let status = status.as_ref();
    let perf = perf.as_ref();
    let battery = battery_info(status, &t);
    let network = network_info(status, &t);
    let bluetooth = bluetooth_info(status, &t);
    let volume = status.and_then(|status| status.volume.clone());
    let brightness = status.and_then(|status| status.brightness);
    let power_mode = status.and_then(|status| status.power_mode);
    let cpu = format_percent(perf.and_then(|perf| perf.cpu_percent));
    let memory = match perf.filter(|perf| perf.memory_used_mb.is_some()) {
        Some(perf) => format!(
            "{} / {}",
            format_megabytes(perf.memory_used_mb),
            format_megabytes(perf.memory_total_mb)
        ),
        None => "—".to_string(),
    };
    let gpu = perf.and_then(|perf| perf.gpu_percent);

    // The tiles first even with downloads above them, unless opened from the system bar's Downloads item: then the
    // first row's title (never a button, so A on a fresh panel never stops or reorders a download).
    let preferred_child_focus_key = downloads_focus_key
        .filter(|_| focus == Some(QuickpanelFocus::Downloads))
        .unwrap_or_else(|| "quickpanel:battery".to_string());

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            focus_key: "quickpanel",
            preferred_child_focus_key,
            title: clock.time,
            subtitle: clock.date,
            on_close,
            class: "quickpanel",
            body_class: "quickpanel__body",
            aria_label: t.t("quickPanel.label"),

            if let Some(title) = running_title {
                div { class: "qp-playing",
                    span { class: "qp-playing__dot", aria_hidden: "true" }
                    span { class: "u-truncate",
                        {t.tv("quickPanel.playing", translate_vars! { "title" => title })}
                    }
                }
            }

            if downloads {
                div { class: "qp-group",
                    div { class: "qp-group__title", {t.t("quickPanel.downloads")} }
                    DownloadQueueList {
                        focus_key: DOWNLOADS_KEY,
                        fallback_focus_key: "quickpanel:battery",
                    }
                }
            }

            div { class: "qp-tiles",
                Tile {
                    focus_key: "quickpanel:battery",
                    icon: battery.icon,
                    value: battery.value,
                    detail: battery.detail,
                    on_press: |_: ()| open_windows(WindowsSettingsPage::Power),
                }
                Tile {
                    focus_key: "quickpanel:network",
                    icon: network.icon,
                    value: network.value,
                    detail: network.detail,
                    on_press: |_: ()| open_windows(WindowsSettingsPage::Wifi),
                }
                Tile {
                    focus_key: "quickpanel:bluetooth",
                    icon: bluetooth.icon,
                    value: bluetooth.value,
                    detail: bluetooth.detail,
                    on_press: |_: ()| open_windows(WindowsSettingsPage::Bluetooth),
                }
            }

            div { class: "qp-group",
                if let Some(volume) = volume {
                    VolumeRow { volume }
                }
                if let Some(brightness) = brightness {
                    Slider {
                        focus_key: "quickpanel:brightness",
                        icon: rsx! { Sun {} },
                        label: t.t("quickPanel.brightness"),
                        value: brightness,
                        on_change: |percent: f64| {
                            SYSTEM_STORE
                                .patch_status(SystemStatusPatch {
                                    brightness: Some(Some(percent)),
                                    ..Default::default()
                                });
                        },
                        on_commit: commit_brightness,
                    }
                }
            }

            if power_mode.is_some() {
                div { class: "qp-group",
                    div { class: "qp-group__title", {t.t("quickPanel.powerMode.title")} }
                    div {
                        class: "qp-segmented",
                        role: "radiogroup",
                        aria_label: t.t("quickPanel.powerMode.title"),
                        for PowerModeButton { value , label } in power_modes(&t) {
                            Button {
                                key: "{value.as_str()}",
                                focus_key: "quickpanel:mode:{value.as_str()}",
                                class: cx!(
                                    "qp-segmented__item",
                                    (power_mode == Some(value)).then_some("qp-segmented__item--on")
                                ),
                                variant: if power_mode == Some(value) {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                },
                                on_press: move |_: ()| set_mode(value, power_mode),
                                aria_label: t.tv(
                                    "quickPanel.powerMode.buttonLabel",
                                    translate_vars! { "mode" => &label },
                                ),
                                "{label}"
                            }
                        }
                    }
                }
            }

            div { class: "qp-group",
                div { class: "qp-group__title", {t.t("quickPanel.power")} }
                PowerMenu {
                    focus_key: "quickpanel:power",
                    on_action: move |action: PowerAction| {
                        if action == PowerAction::Minimize {
                            on_close.call(());
                        }
                    },
                }
            }

            div { class: "qp-group",
                div { class: "qp-group__title", {t.t("quickPanel.performance.title")} }
                div { class: "qp-perf",
                    Stat {
                        label: rsx! { {t.t("quickPanel.performance.cpu")} },
                        value: rsx! { "{cpu}" },
                    }
                    Stat {
                        label: rsx! { {t.t("quickPanel.performance.memory")} },
                        value: rsx! { "{memory}" },
                    }
                    if gpu.is_some() {
                        Stat {
                            label: rsx! { {t.t("quickPanel.performance.gpu")} },
                            value: rsx! { {format_percent(gpu)} },
                        }
                    }
                }
            }

            if host().os_settings {
                div { class: "qp-group",
                    div { class: "qp-group__title",
                        if IS_ANDROID {
                            {t.t("settingsSystem.android.title")}
                        } else {
                            {t.t("quickPanel.windowsSettings.title")}
                        }
                    }
                    div { class: "qp-shortcuts",
                        for Shortcut { page , label , icon } in shortcuts(&t) {
                            Button {
                                key: "{page.as_str()}",
                                focus_key: "quickpanel:win:{page.as_str()}",
                                class: "qp-shortcut",
                                icon,
                                on_press: move |_: ()| open_windows(page),
                                "{label}"
                            }
                        }
                    }
                }
            }

            ButtonHints {
                hints: vec![
                    Hint {
                        button: HintButton::A,
                        label: t.t("quickPanel.hints.select"),
                    },
                    Hint {
                        button: HintButton::B,
                        label: t.t("quickPanel.hints.close"),
                    },
                ],
            }
        }
    }
}

/// The volume slider and its mute button (inline in the original's JSX; it has no state of its own).
#[component]
fn VolumeRow(volume: SystemStatusVolume) -> Element {
    let t = use_t();
    let muted = volume.muted;
    let muted_text = t.t("quickPanel.volume.muted");
    rsx! {
        div { class: "qp-volume",
            Slider {
                class: "qp-volume__slider",
                focus_key: "quickpanel:volume",
                icon: volume_icon(muted),
                label: t.t("quickPanel.volume.label"),
                value: volume.level,
                on_change: |level: f64| {
                    SYSTEM_STORE
                        .patch_status(SystemStatusPatch {
                            volume: Some(Some(SystemStatusVolume { level, muted: false })),
                            ..Default::default()
                        });
                },
                on_commit: move |level: f64| commit_volume(level, muted),
                format_value: move |v: f64| {
                    if muted { muted_text.clone() } else { format!("{}%", js_round(v)) }
                },
            }
            IconButton {
                focus_key: "quickpanel:mute",
                icon: volume_icon(muted),
                aria_label: if muted {
                    t.t("quickPanel.volume.unmute")
                } else {
                    t.t("quickPanel.volume.mute")
                },
                active: muted,
                on_press: move |_: ()| toggle_mute(&volume),
            }
        }
    }
}
