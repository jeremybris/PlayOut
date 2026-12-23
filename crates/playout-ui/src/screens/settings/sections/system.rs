//! Settings › System: the port of sections/System.tsx.

use dioxus::prelude::*;
use playout_shared::api::ApiResult;
use playout_shared::controller_wake::ControllerWakeStatus;
use playout_shared::memory::MemoryStatus;
use playout_shared::overlay::{PerformanceStatus, PowerHelperState, WattsBackendStatusState};
use playout_shared::translate_vars;
use playout_shared::types::{
    EnabledSetting, MusicSettingsGameStart, MusicSettingsPatch, PerformanceSettingsDynamic,
    PerformanceSettingsPatch, PlayOutEvent, PlayOutEventName, PowerAction, SettingsPatch,
    SystemSettingsPatch, WindowsSettingsPage,
};

use super::alive::use_alive;
use super::controller_wake_text::{controller_wake_text, show_controller_wake_text};
use super::memory_text::{memory_result_line, memory_tier_hint};
use crate::api::client::api;
use crate::api_ctx;
use crate::components::button::{Button, ButtonVariant};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::slider::Slider;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::i18n::{languages, use_language, use_t, T};
use crate::icons::{
    Bluetooth, BrushCleaning, Download, Gamepad2, Gauge, Languages, ListMusic, LogOut, MemoryStick,
    Minimize2, Monitor, Moon, Music, Power, Target, Trash2, TrendingDown, TrendingUp, Volume2,
    Wifi, Zap,
};
use crate::lib::format::intl::js_round;
use crate::lib::host::{host, IS_ANDROID};
use crate::overlay::options::{
    default_profile_options, game_start_options, target_fps_options, watts_bound_options,
};
use crate::overlay::text::{
    dynamic_available, effective_default_profile, watts_backend_text, watts_range, ProfileChoice,
};
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::settings::common::{fk, SectionProps, LOG};
use crate::screens::settings::path_row::PathRow;
use crate::state::library_tabs::flush_library_tabs;
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::System;

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// `busy ? <Spinner size="sm" /> : icon`.
fn busy_icon(busy: bool, icon: Element) -> Element {
    if busy {
        rsx! {
            Spinner { size: SpinnerSize::Sm }
        }
    } else {
        icon
    }
}

fn system_patch(system: SystemSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        system: Some(system),
        ..Default::default()
    }
}

fn performance_patch(performance: PerformanceSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        performance: Some(performance),
        ..Default::default()
    }
}

fn music_patch(music: MusicSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        music: Some(music),
        ..Default::default()
    }
}

/// One of the Windows Settings shortcuts.
struct WindowsPage {
    page: WindowsSettingsPage,
    label: String,
    icon: Element,
}

/// The Windows Settings shortcuts, labelled in the current language (built per render, never kept).
fn windows_pages(t: &T) -> Vec<WindowsPage> {
    let entry = |page: WindowsSettingsPage, key: &str, icon: Element| WindowsPage {
        page,
        label: t.t(key),
        icon,
    };
    vec![
        entry(
            WindowsSettingsPage::Bluetooth,
            "settingsSystem.windows.pages.bluetooth",
            rsx! { Bluetooth {} },
        ),
        entry(
            WindowsSettingsPage::Wifi,
            "settingsSystem.windows.pages.wifi",
            rsx! { Wifi {} },
        ),
        entry(
            WindowsSettingsPage::Sound,
            "settingsSystem.windows.pages.sound",
            rsx! { Volume2 {} },
        ),
        entry(
            WindowsSettingsPage::Display,
            "settingsSystem.windows.pages.display",
            rsx! { Monitor {} },
        ),
        entry(
            WindowsSettingsPage::Power,
            "settingsSystem.windows.pages.power",
            rsx! { Zap {} },
        ),
        entry(
            WindowsSettingsPage::Gamepad,
            "settingsSystem.windows.pages.controllers",
            rsx! { Gamepad2 {} },
        ),
    ]
}

/// PlayOut's language (playout_shared::i18n): every language PlayOut has, by its own name, the machine-made ones
/// marked. The choice applies at once, here and in the core.
#[component]
fn LanguageGroup(patch: EventHandler<SettingsPatch>) -> Element {
    let t = use_t();
    // The language shown, not the saved code: one PlayOut does not have (or none yet) shows as what is used instead.
    let value = use_language();
    let options: Vec<SelectOption> = languages()
        .into_iter()
        .map(|lang| {
            let label = if lang.machine_translated {
                t.tv(
                    "settingsSystem.language.machineTranslated",
                    translate_vars! { "language" => lang.native_name },
                )
            } else {
                lang.native_name
            };
            SelectOption::new(lang.code, label)
        })
        .collect();
    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsSystem.language.title")} }
            SelectField {
                focus_key: fk(SECTION, "language"),
                icon: rsx! { Languages {} },
                label: t.t("settingsSystem.language.label"),
                description: t.t("settingsSystem.language.description"),
                value,
                options,
                on_change: move |v: String| {
                    patch.call(system_patch(SystemSettingsPatch {
                        language: Some(v),
                        ..Default::default()
                    }));
                },
            }
        }
    }
}

/// The power profiles' status (the watts backend), loaded once and kept current by 'performance:status'.
fn use_performance_status() -> Signal<Option<PerformanceStatus>> {
    let mut status = use_signal(|| None::<PerformanceStatus>);
    use_mount(move || {
        let task = spawn(async move {
            match api().get_performance_status().await {
                Ok(next) => status.set(Some(next)),
                Err(err) => LOG.error(format_args!("getPerformanceStatus failed: {err}")),
            }
        });
        let off = api_ctx::on(PlayOutEventName::PerformanceStatus, move |event| {
            if let PlayOutEvent::PerformanceStatus(next) = event {
                let mut status = status;
                set_if_changed(&mut status, Some(next.clone()));
            }
        });
        move || {
            task.cancel();
            off();
        }
    });
    status
}

/// A watts bound's value in its field: the watts as text, 'none' for the PC's own.
fn bound_value(watts: Option<f64>) -> String {
    watts.map_or_else(|| "none".to_string(), |watts| watts.to_string())
}

/// The watts a bound's option stands for; None: the PC's own. (Every option but 'none' is a number written out.)
fn bound(value: &str) -> Option<f64> {
    value.parse().ok()
}

/// Power profiles (docs/home-overlay.md): the default for games, per game, watts and the power helper.
#[component]
fn PowerProfilesGroup(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let performance = &settings.performance;
    let t = use_t();
    let status = use_performance_status();
    let mut busy = use_signal(|| false);
    let alive = use_alive();
    let status_now = status();
    let watts = status_now.as_ref().map(|status| &status.watts);
    let watts_state = watts.map(|watts| watts.state);
    let helper_state = status_now.as_ref().and_then(|status| status.helper);
    let dynamic = dynamic_available(helper_state);
    let range = watts_range(watts);
    let limits = performance.dynamic.clone();

    let patch_dynamic = move |dynamic: PerformanceSettingsDynamic| {
        patch.call(performance_patch(PerformanceSettingsPatch {
            dynamic: Some(dynamic),
            ..Default::default()
        }));
    };

    let helper = use_callback({
        let t = t.clone();
        move |install: bool| {
            if busy() {
                return;
            }
            busy.set(true);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                let answer: ApiResult<PerformanceStatus> = if install {
                    api().install_power_helper().await
                } else {
                    api().remove_power_helper().await
                };
                match answer {
                    Ok(next) => alive.set(status, Some(next)),
                    Err(err) => {
                        let what = if install { "install" } else { "remove" };
                        LOG.error(format_args!("{what}PowerHelper failed: {err}"));
                        toast_error(&t.t(if install {
                            "settingsSystem.power.helper.installFailed"
                        } else {
                            "settingsSystem.power.helper.removeFailed"
                        }));
                    }
                }
                alive.set(busy, false);
            });
        }
    });

    let is_busy = busy();
    let outdated = helper_state == Some(PowerHelperState::Outdated);
    let can_install = watts_state == Some(WattsBackendStatusState::NotInstalled)
        || (outdated && watts_state == Some(WattsBackendStatusState::Ready));
    let can_remove = matches!(
        watts_state,
        Some(WattsBackendStatusState::Ready | WattsBackendStatusState::Error)
    );

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsSystem.power.title")} }
            p { class: "settings-note",
                {t.t(if dynamic {
                    "settingsSystem.power.noteDynamic"
                } else {
                    "settingsSystem.power.noteStatic"
                })}
            }
            SelectField {
                focus_key: fk(SECTION, "defaultProfile"),
                icon: rsx! { Gauge {} },
                label: t.t("settingsSystem.power.defaultProfile.label"),
                description: t.t("settingsSystem.power.defaultProfile.description"),
                value: effective_default_profile(performance.default_profile, helper_state),
                options: default_profile_options(helper_state),
                on_change: move |v: ProfileChoice| {
                    patch.call(performance_patch(PerformanceSettingsPatch {
                        default_profile: Some(v.into()),
                        ..Default::default()
                    }));
                },
            }
            if dynamic {
                SelectField {
                    focus_key: fk(SECTION, "targetFps"),
                    icon: rsx! { Target {} },
                    label: t.t("settingsSystem.power.targetFps.label"),
                    description: t.t("settingsSystem.power.targetFps.description"),
                    value: limits.target_fps.to_string(),
                    options: target_fps_options(Some(limits.target_fps)),
                    on_change: {
                        let limits = limits.clone();
                        move |v: String| {
                            // Every option is a whole number written out (target_fps_options).
                            let Ok(target_fps) = v.parse::<i64>() else {
                                return;
                            };
                            patch_dynamic(PerformanceSettingsDynamic { target_fps, ..limits.clone() });
                        }
                    },
                }
                SelectField {
                    focus_key: fk(SECTION, "dynamicMin"),
                    icon: rsx! { TrendingDown {} },
                    label: t.t("settingsSystem.power.dynamicMin.label"),
                    description: t.t("settingsSystem.power.dynamicMin.description"),
                    value: bound_value(limits.min_watts),
                    options: watts_bound_options(range, limits.min_watts),
                    on_change: {
                        let limits = limits.clone();
                        move |v: String| {
                            patch_dynamic(PerformanceSettingsDynamic {
                                min_watts: bound(&v),
                                ..limits.clone()
                            });
                        }
                    },
                }
                SelectField {
                    focus_key: fk(SECTION, "dynamicMax"),
                    icon: rsx! { TrendingUp {} },
                    label: t.t("settingsSystem.power.dynamicMax.label"),
                    description: t.t("settingsSystem.power.dynamicMax.description"),
                    value: bound_value(limits.max_watts),
                    options: watts_bound_options(range, limits.max_watts),
                    on_change: {
                        let limits = limits.clone();
                        move |v: String| {
                            patch_dynamic(PerformanceSettingsDynamic {
                                max_watts: bound(&v),
                                ..limits.clone()
                            });
                        }
                    },
                }
            }
            Toggle {
                focus_key: fk(SECTION, "perGame"),
                icon: rsx! { Gamepad2 {} },
                label: t.t("settingsSystem.power.perGame.label"),
                description: t.t("settingsSystem.power.perGame.description"),
                checked: performance.per_game,
                on_change: move |v: bool| {
                    patch.call(performance_patch(PerformanceSettingsPatch {
                        per_game: Some(v),
                        ..Default::default()
                    }));
                },
            }
            Toggle {
                focus_key: fk(SECTION, "useWatts"),
                icon: rsx! { Zap {} },
                label: t.t("settingsSystem.power.useWatts.label"),
                description: t.t("settingsSystem.power.useWatts.description"),
                checked: performance.use_watts,
                on_change: move |v: bool| {
                    patch.call(performance_patch(PerformanceSettingsPatch {
                        use_watts: Some(v),
                        ..Default::default()
                    }));
                },
            }
            div { class: "settings-row",
                span { class: "control__icon", Zap {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsSystem.power.helper.label")} }
                    span { class: "settings-row__desc", role: "status", {watts_backend_text(watts)} }
                }
                div { class: "settings-row__actions",
                    if can_install {
                        Button {
                            focus_key: fk(SECTION, "helperInstall"),
                            icon: busy_icon(is_busy, rsx! { Download {} }),
                            aria_disabled: is_busy,
                            on_press: move |_: ()| helper.call(true),
                            {t.t(if outdated {
                                "settingsSystem.power.helper.update"
                            } else {
                                "settingsSystem.power.helper.install"
                            })}
                        }
                    }
                    if can_remove {
                        Button {
                            focus_key: fk(SECTION, "helperRemove"),
                            icon: busy_icon(is_busy, rsx! { Trash2 {} }),
                            aria_disabled: is_busy,
                            on_press: move |_: ()| helper.call(false),
                            {t.t("settingsSystem.power.helper.remove")}
                        }
                    }
                }
            }
        }
    }
}

/// Wake with the Xbox button (playout_core::controller_wake): the switch, and under it what Windows reports (read when
/// the page opens, and again after the administrator step).
#[component]
fn ControllerWakeToggle(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let on = settings.system.controller_wake;
    let t = use_t();
    let mut status = use_signal(|| None::<ControllerWakeStatus>);
    use_effect_with(on, move |_on| {
        let task = spawn(async move {
            match api().get_controller_wake_status().await {
                Ok(next) => status.set(Some(next)),
                Err(err) => LOG.error(format_args!("getControllerWakeStatus failed: {err}")),
            }
        });
        let off = api_ctx::on(PlayOutEventName::ControllerWakeStatus, move |event| {
            if let PlayOutEvent::ControllerWakeStatus(next) = event {
                let mut status = status;
                set_if_changed(&mut status, Some(next.clone()));
            }
        });
        move || {
            task.cancel();
            off();
        }
    });
    let text = status()
        .map(|status| ControllerWakeStatus {
            enabled: on,
            ..status
        })
        .filter(show_controller_wake_text)
        .map(|status| controller_wake_text(&status));
    rsx! {
        Toggle {
            focus_key: fk(SECTION, "controllerWake"),
            icon: rsx! { Gamepad2 {} },
            label: t.t("settingsSystem.startup.controllerWake.label"),
            description: t.t("settingsSystem.startup.controllerWake.description"),
            checked: on,
            on_change: move |v: bool| {
                patch.call(system_patch(SystemSettingsPatch {
                    controller_wake: Some(v),
                    ..Default::default()
                }));
            },
        }
        if let Some(text) = text {
            p { class: "settings-note", role: "status", "{text}" }
        }
    }
}

/// The memory cleanup's status, loaded once and kept current by 'memory:status'.
fn use_memory_status() -> Signal<Option<MemoryStatus>> {
    let mut status = use_signal(|| None::<MemoryStatus>);
    use_mount(move || {
        let task = spawn(async move {
            match api().get_memory_status().await {
                Ok(next) => status.set(Some(next)),
                Err(err) => LOG.error(format_args!("getMemoryStatus failed: {err}")),
            }
        });
        let off = api_ctx::on(PlayOutEventName::MemoryStatus, move |event| {
            if let PlayOutEvent::MemoryStatus(next) = event {
                let mut status = status;
                set_if_changed(&mut status, Some(next.clone()));
            }
        });
        move || {
            task.cancel();
            off();
        }
    });
    status
}

/// Free up memory while PlayOut is running (docs/USER-GUIDE.md): the switch, the button and the last result.
#[component]
fn MemoryGroup(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let t = use_t();
    let status = use_memory_status();
    let mut busy = use_signal(|| false);
    let alive = use_alive();
    // "2 minutes ago" moves on while the page stays open.
    let mut now = use_signal(rt::date_now);
    use_mount(move || {
        let timer = rt::set_interval(30_000, move || {
            set_if_changed(&mut now, rt::date_now());
        });
        move || rt::clear_interval(timer)
    });
    let mut status_now = status();
    let running = busy() || status_now.as_ref().is_some_and(|status| status.running);
    let hint = memory_tier_hint(status_now.as_ref().map(|status| status.system_wide));
    if let Some(status) = &mut status_now {
        status.running = running;
    }
    let result_line = memory_result_line(status_now.as_ref(), now());

    let free_now = {
        let t = t.clone();
        move |_: ()| {
            if running {
                return;
            }
            busy.set(true);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                match api().free_memory_now().await {
                    Ok(next) => {
                        alive.set(now, rt::date_now());
                        alive.set(status, Some(next));
                    }
                    Err(err) => {
                        LOG.error(format_args!("freeMemoryNow failed: {err}"));
                        toast_error(&t.t("settingsSystem.memory.failed"));
                    }
                }
                alive.set(busy, false);
            });
        }
    };

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsSystem.memory.title")} }
            Toggle {
                focus_key: fk(SECTION, "memory"),
                icon: rsx! { MemoryStick {} },
                label: t.t("settingsSystem.memory.label"),
                description: t.t("settingsSystem.memory.description"),
                checked: settings.performance.memory.enabled,
                on_change: move |v: bool| {
                    patch.call(performance_patch(PerformanceSettingsPatch {
                        memory: Some(EnabledSetting { enabled: v }),
                        ..Default::default()
                    }));
                },
            }
            div { class: "settings-row",
                span { class: "control__icon", BrushCleaning {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsSystem.memory.manual")} }
                    span { class: "settings-row__desc", role: "status", "{result_line}" }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "memoryNow"),
                        icon: busy_icon(running, rsx! { BrushCleaning {} }),
                        aria_disabled: running,
                        on_press: free_now,
                        {t.t("settingsSystem.memory.freeNow")}
                    }
                }
            }
            if let Some(hint) = hint {
                p { class: "settings-note", "{hint}" }
            }
        }
    }
}

/// The overlay's music player: the folder, what happens when a game starts, the volume.
#[component]
fn MusicGroup(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let music = &settings.music;
    let t = use_t();
    let alive = use_alive();
    let choose = {
        let t = t.clone();
        move |_: ()| {
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                match api().choose_music_folder().await {
                    Ok(folder) => {
                        let Some(folder) = folder.filter(|folder| !folder.is_empty()) else {
                            return;
                        };
                        let next = music_patch(MusicSettingsPatch {
                            folder: Some(Some(folder)),
                            ..Default::default()
                        });
                        // The folder is saved also when Settings closed while it was being picked: `patch` is gone
                        // then, so the store is asked itself.
                        if alive.get() {
                            patch.call(next);
                        } else {
                            SETTINGS_STORE.update(next).await;
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("chooseMusicFolder failed: {err}"));
                        toast_error(&t.t("settingsSystem.music.folder.chooseFailed"));
                    }
                }
            });
        }
    };
    let clear = use_callback(move |_: ()| {
        patch.call(music_patch(MusicSettingsPatch {
            folder: Some(None),
            ..Default::default()
        }));
    });
    let has_folder = music
        .folder
        .as_deref()
        .is_some_and(|folder| !folder.is_empty());

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsSystem.music.title")} }
            PathRow {
                focus_key: fk(SECTION, "musicFolder"),
                icon: rsx! { Music {} },
                label: t.t("settingsSystem.music.folder.label"),
                description: t.t("settingsSystem.music.folder.description"),
                value: music.folder.clone(),
                placeholder: t.t("settingsSystem.music.folder.notSet"),
                on_choose: choose,
                on_clear: has_folder.then_some(clear),
            }
            SelectField {
                focus_key: fk(SECTION, "musicGameStart"),
                icon: rsx! { ListMusic {} },
                label: t.t("settingsSystem.music.gameStart.label"),
                description: t.t("settingsSystem.music.gameStart.description"),
                value: music.game_start,
                options: game_start_options(),
                on_change: move |v: MusicSettingsGameStart| {
                    patch.call(music_patch(MusicSettingsPatch {
                        game_start: Some(v),
                        ..Default::default()
                    }));
                },
            }
            p { class: "settings-note", {t.t("settingsSystem.music.note")} }
            Slider {
                focus_key: fk(SECTION, "musicVolume"),
                icon: rsx! { Volume2 {} },
                label: t.t("settingsSystem.music.volume"),
                value: js_round(music.volume * 100.0),
                step: 5.0,
                on_change: move |v: f64| {
                    patch.call(music_patch(MusicSettingsPatch {
                        volume: Some(v / 100.0),
                        ..Default::default()
                    }));
                },
            }
        }
    }
}

fn open_windows(page: WindowsSettingsPage, t: &T) {
    let t = t.clone();
    rt::spawn_detached(async move {
        if let Err(err) = api().open_windows_settings(page).await {
            LOG.error(format_args!("openWindowsSettings({page}) failed: {err}"));
            toast_error(&t.t("settingsSystem.windows.failed"));
        }
    });
}

fn exit(t: &T) {
    flush_library_tabs();
    let t = t.clone();
    rt::spawn_detached(async move {
        if let Err(err) = api().power_action(PowerAction::Exit).await {
            LOG.error(format_args!("powerAction(exit) failed: {err}"));
            toast_error(&t.t("settingsSystem.exit.failed"));
        }
    });
}

/// Language, startup, power confirmation, power profiles, music, Windows settings shortcuts and Exit.
#[component]
pub fn SystemSection(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let t = use_t();
    let system = &settings.system;
    let host = host();

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsSystem.title")} }
                p { class: "settings-section__lead", {t.t("settingsSystem.lead")} }
            }
            if host.exit {
                Button {
                    focus_key: fk(SECTION, "exit"),
                    variant: ButtonVariant::Danger,
                    icon: rsx! { LogOut {} },
                    on_press: {
                        let t = t.clone();
                        move |_: ()| exit(&t)
                    },
                    {t.t("settingsSystem.exit.button")}
                }
            }
        }

        LanguageGroup { patch }

        // Start with the system and the tray are a desktop's; sleep/wake handling and the power tools are Windows'.
        if host.autostart {
            div { class: "section",
                div { class: "section__title", {t.t("settingsSystem.startup.title")} }
                Toggle {
                    focus_key: fk(SECTION, "login"),
                    icon: rsx! { Power {} },
                    label: t.t("settingsSystem.startup.launchAtLogin.label"),
                    description: t.t("settingsSystem.startup.launchAtLogin.description"),
                    checked: system.launch_at_login,
                    on_change: move |v: bool| {
                        patch.call(system_patch(SystemSettingsPatch {
                            launch_at_login: Some(v),
                            ..Default::default()
                        }));
                    },
                }
                Toggle {
                    focus_key: fk(SECTION, "tray"),
                    icon: rsx! { Minimize2 {} },
                    label: t.t("settingsSystem.startup.minimizeToTray.label"),
                    description: t.t("settingsSystem.startup.minimizeToTray.description"),
                    checked: system.minimize_to_tray,
                    on_change: move |v: bool| {
                        patch.call(system_patch(SystemSettingsPatch {
                            minimize_to_tray: Some(v),
                            ..Default::default()
                        }));
                    },
                }
                if host.sleep_wake {
                    Toggle {
                        focus_key: fk(SECTION, "sleepWake"),
                        icon: rsx! { Moon {} },
                        label: t.t("settingsSystem.startup.enhancedSleepWake.label"),
                        description: t.t("settingsSystem.startup.enhancedSleepWake.description"),
                        checked: system.enhanced_sleep_wake,
                        on_change: move |v: bool| {
                            patch.call(system_patch(SystemSettingsPatch {
                                enhanced_sleep_wake: Some(v),
                                ..Default::default()
                            }));
                        },
                    }
                }
                if host.sleep_wake {
                    ControllerWakeToggle { settings: settings.clone(), patch }
                }
            }
        }

        if host.overlay {
            PowerProfilesGroup { settings: settings.clone(), patch }
        }
        if host.overlay {
            MemoryGroup { settings: settings.clone(), patch }
        }
        if host.overlay {
            MusicGroup { settings: settings.clone(), patch }
        }

        if host.os_settings {
            div { class: "section",
                div { class: "section__title",
                    {t.t(if IS_ANDROID {
                        "settingsSystem.android.title"
                    } else {
                        "settingsSystem.windows.title"
                    })}
                }
                p { class: "settings-note",
                    {t.t(if IS_ANDROID {
                        "settingsSystem.android.note"
                    } else {
                        "settingsSystem.windows.note"
                    })}
                }
                div { class: "shortcuts",
                    for WindowsPage { page, label, icon } in windows_pages(&t) {
                        Button {
                            key: "{page}",
                            focus_key: fk(SECTION, &format!("win:{page}")),
                            icon,
                            on_press: {
                                let t = t.clone();
                                move |_: ()| open_windows(page, &t)
                            },
                            "{label}"
                        }
                    }
                }
            }
        }
    }
}
