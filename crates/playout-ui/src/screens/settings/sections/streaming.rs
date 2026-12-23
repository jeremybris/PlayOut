//! Settings > Streaming: the port of sections/Streaming.tsx.

use std::future::Future;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::translate_vars;
use playout_shared::types::{
    DiscoveredHost, PairedComputer, PairedHost, SettingsPatch, StreamResolution,
    StreamingHostStatus, StreamingHostStatusState, StreamingSettings, StreamingSettingsPatch,
    StreamingStatus, StreamingToolStatusState,
};

use super::alive::{use_alive, Alive};
use super::streaming_text::{
    countdown, emulation_sync_line, firewall_hint, host_line, locked_line, pin_input,
    port_forwarding_line, tool_line,
};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::TextField;
use crate::components::toggle::Toggle;
use crate::cx;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::i18n::{use_t, T};
use crate::icons::{
    Cast, Check, Columns3, ExternalLink, FolderSync, Gamepad2, Gauge, Globe, Hourglass, KeyRound,
    Laptop, Library, Monitor, MonitorPlay, Network, Plus, RefreshCw, Search, Server, Star, Timer,
    Trash2, X,
};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{focused_key, set_focus};
use crate::lib::format::format_relative_day;
use crate::lib::format::intl::js_trim;
use crate::lib::ipc_error::ipc_error_message;
use crate::react::*;
use crate::rt;
use crate::screens::settings::common::{fk, SectionProps, LOG};
use crate::state::streaming::{use_streaming_store, STREAMING_STORE};
use crate::state::ui::{use_ui_store, Modal, SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Streaming;

fn pin_key() -> String {
    fk(SECTION, "pin")
}

fn address_key() -> String {
    fk(SECTION, "address")
}

fn wan_key() -> String {
    fk(SECTION, "host-wan-field")
}

fn enter_address_key() -> String {
    fk(SECTION, "enterAddress")
}

/// One key for Show PIN and Cancel: the button swaps in place, so focus stays on it.
fn pair_toggle_key() -> String {
    fk(SECTION, "pairToggle")
}

const VIGEMBUS_URL: &str = "https://github.com/nefarius/ViGEmBus/releases/latest";
const SUNSHINE_URL: &str = "https://github.com/LizardByte/Sunshine";
const MOONLIGHT_URL: &str = "https://github.com/moonlight-stream/moonlight-qt";

// The option lists are built per render: their automatic entries are words in the current language. Sizes, frame
// rates and bitrates are units, written the same in every language.
fn resolutions(t: &T) -> Vec<SelectOption<StreamResolution>> {
    vec![
        SelectOption::new(
            StreamResolution::Auto,
            t.t("settingsStreaming.resolutionAuto"),
        ),
        SelectOption::new(StreamResolution::R720, "720p"),
        SelectOption::new(StreamResolution::R1080, "1080p"),
        SelectOption::new(StreamResolution::R1440, "1440p"),
        SelectOption::new(StreamResolution::R4K, "4K"),
    ]
}

// PORT-NOTE: the original's frame rate and bitrate options were the numbers written as text, as its SelectField only
// took strings; here they are the settings' own numbers.
const FRAME_RATES: [i64; 3] = [30, 60, 120];

fn frame_rates() -> Vec<SelectOption<i64>> {
    FRAME_RATES
        .iter()
        .map(|fps| SelectOption::new(*fps, format!("{fps} fps")))
        .collect()
}

const BITRATE_VALUES: [i64; 6] = [0, 10_000, 20_000, 40_000, 80_000, 150_000];

fn bitrates(t: &T) -> Vec<SelectOption<i64>> {
    BITRATE_VALUES
        .iter()
        .map(|value| {
            let label = if *value == 0 {
                t.t("settingsStreaming.bitrateAuto")
            } else {
                format!("{} Mbps", value / 1000)
            };
            SelectOption::new(*value, label)
        })
        .collect()
}

/// A clock that ticks every second while `active` (the PIN countdown and the lock-out).
fn use_now(active: bool) -> i64 {
    let mut now = use_signal(rt::date_now);
    use_effect_with(active, move |active| {
        if !*active {
            return no_cleanup();
        }
        let mut tick = move || {
            set_if_changed(&mut now, rt::date_now());
        };
        // The first tick right away: the clock may be stale from the last time it ran.
        let first = rt::set_timeout(0, tick);
        let timer = rt::set_interval(1000, move || tick());
        cleanup(move || {
            rt::clear_timeout(first);
            rt::clear_interval(timer);
        })
    });
    now()
}

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// `ipcErrorMessage(err) || fallback`.
fn error_text(err: &ApiError, fallback: impl FnOnce() -> String) -> String {
    let message = ipc_error_message(err);
    if message.is_empty() {
        fallback()
    } else {
        message
    }
}

fn open_link(url: &'static str, t: &T) {
    let t = t.clone();
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(url).await {
            LOG.error(format_args!("openExternal failed: {err}"));
            toast_error(&t.t("settingsStreaming.openLinkFailed"));
        }
    });
}

/// `useStreamingStore.setState({ status: next })`.
fn set_status(next: StreamingStatus) {
    STREAMING_STORE.set_state(|s| s.status = Some(next.into()));
}

/// Read the status and the remote library again.
fn load_streaming() {
    rt::spawn_detached(async {
        STREAMING_STORE.load().await;
    });
}

fn patch_streaming(patch: EventHandler<SettingsPatch>, streaming: StreamingSettingsPatch) {
    patch.call(SettingsPatch {
        streaming: Some(streaming),
        ..Default::default()
    });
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

/// The handler of the Back button alone.
fn on_back(handler: impl Fn() -> bool + 'static) -> ActionHandlers {
    let handler: ActionHandler = Rc::new(move |_action, _source| handler());
    [(ButtonAction::Back, handler)].into_iter().collect()
}

#[component]
fn ProgressBar(percent: Option<f64>, label: String) -> Element {
    rsx! {
        span {
            class: cx!("update-progress", percent.is_none().then_some("update-progress--indeterminate")),
            style: percent.map(|percent| format!("--p: {percent};")),
            role: "progressbar",
            aria_label: "{label}",
            aria_valuemin: "0",
            aria_valuemax: "100",
            aria_valuenow: percent.map(|percent| percent.to_string()),
        }
    }
}

/// Settings > Streaming: this PC as a host for other PlayOut computers (Sunshine, port forwarding, the pairing PIN,
/// paired computers), and this PC as a client of paired hosts (pairing with a host's PIN, Moonlight, stream quality).
/// Status comes from state/streaming.rs; the host itself follows `streaming.host_enabled` in the core.
#[component]
pub fn StreamingSection(props: SectionProps) -> Element {
    let SectionProps { settings, patch } = props;
    let t = use_t();
    let status = use_streaming_store(|s| s.status.clone());
    use_mount(load_streaming);
    let streaming = &settings.streaming;
    let status: Option<StreamingStatus> =
        status.as_ref().map(|status| StreamingStatus::clone(status));
    let host = status.as_ref().map(|status| status.host.clone());

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsStreaming.title")} }
                p { class: "settings-section__lead", {t.t("settingsStreaming.lead")} }
            }
        }
        HostPart {
            enabled: streaming.host_enabled,
            share_logins: streaming.share_logins,
            host,
            patch,
        }
        ClientPart { settings: streaming.clone(), status, patch }
        div { class: "section",
            div { class: "section__title", {t.t("settingsStreaming.emulation.title")} }
            Toggle {
                focus_key: fk(SECTION, "syncEmulation"),
                icon: rsx! { FolderSync {} },
                label: t.t("settingsStreaming.emulation.sync.label"),
                description: t.t("settingsStreaming.emulation.sync.description"),
                checked: streaming.sync_emulation,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        sync_emulation: Some(v),
                        ..Default::default()
                    });
                },
            }
        }
        div { class: "section",
            div { class: "section__title", {t.t("settingsStreaming.sync.title")} }
            Toggle {
                focus_key: fk(SECTION, "syncLibraryTabs"),
                icon: rsx! { Columns3 {} },
                label: t.t("settingsStreaming.sync.tabs.label"),
                description: t.t("settingsStreaming.sync.tabs.description"),
                checked: streaming.sync_library_tabs,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        sync_library_tabs: Some(v),
                        ..Default::default()
                    });
                },
            }
            Toggle {
                focus_key: fk(SECTION, "syncFavorites"),
                icon: rsx! { Star {} },
                label: t.t("settingsStreaming.sync.favorites.label"),
                description: t.t("settingsStreaming.sync.favorites.description"),
                checked: streaming.sync_favorites,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        sync_favorites: Some(v),
                        ..Default::default()
                    });
                },
            }
            Toggle {
                focus_key: fk(SECTION, "syncPlaytime"),
                icon: rsx! { Hourglass {} },
                label: t.t("settingsStreaming.sync.playtime.label"),
                description: t.t("settingsStreaming.sync.playtime.description"),
                checked: streaming.sync_playtime,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        sync_playtime: Some(v),
                        ..Default::default()
                    });
                },
            }
        }
        div { class: "section",
            p { class: "settings-note", {t.t("settingsStreaming.tools")} }
            div { class: "streaming-links",
                Button {
                    focus_key: fk(SECTION, "sunshineLink"),
                    variant: ButtonVariant::Ghost,
                    icon_right: rsx! { ExternalLink {} },
                    on_press: {
                        let t = t.clone();
                        move |_: ()| open_link(SUNSHINE_URL, &t)
                    },
                    "Sunshine"
                }
                Button {
                    focus_key: fk(SECTION, "moonlightLink"),
                    variant: ButtonVariant::Ghost,
                    icon_right: rsx! { ExternalLink {} },
                    on_press: {
                        let t = t.clone();
                        move |_: ()| open_link(MOONLIGHT_URL, &t)
                    },
                    "Moonlight"
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// This PC as host
// ---------------------------------------------------------------------------

/// The host part's calls: each answers the new status, and keeps the pair button busy while it runs.
#[derive(Clone)]
struct HostCalls {
    busy: Signal<bool>,
    alive: Alive,
    t: T,
}

impl HostCalls {
    fn run(
        &self,
        what: &'static str,
        call: impl Future<Output = ApiResult<StreamingStatus>> + 'static,
    ) {
        self.alive.set(self.busy, true);
        let this = self.clone();
        rt::spawn_detached(async move {
            match call.await {
                Ok(next) => set_status(next),
                Err(err) => {
                    LOG.error(format_args!("{what} failed: {err}"));
                    toast_error(&error_text(&err, || {
                        this.t.t("settingsStreaming.host.failed")
                    }));
                }
            }
            this.alive.set(this.busy, false);
        });
    }

    fn remove_client(&self, client: &PairedComputer) {
        let t = &self.t;
        let calls = self.clone();
        let id = client.id.clone();
        UI_STORE.open_modal(Modal::Confirm {
            title: t.tv(
                "settingsStreaming.host.removeClient.title",
                translate_vars! { "name" => &client.name },
            ),
            message: t.tv(
                "settingsStreaming.host.removeClient.message",
                translate_vars! { "name" => &client.name },
            ),
            confirm_label: Some(t.t("settingsStreaming.host.removeClient.confirm")),
            cancel_label: None,
            danger: Some(true),
            option: None,
            on_confirm: Rc::new(move |_checked| {
                let id = id.clone();
                calls.run("removeStreamingClient", async move {
                    api().remove_streaming_client(&id).await
                });
            }),
        });
    }
}

/// A paired computer's line: its address, when it was paired and when it last connected.
fn client_line(client: &PairedComputer, t: &T) -> String {
    let when = |iso: &str| format_relative_day(Some(iso), None, None).to_lowercase();
    let last_seen = client.last_seen.as_deref().filter(|at| !at.is_empty());
    let parts = [
        client.address.clone().unwrap_or_default(),
        t.tv(
            "settingsStreaming.host.pairedOn",
            translate_vars! { "when" => when(&client.paired_at) },
        ),
        last_seen.map_or_else(String::new, |last_seen| {
            t.tv(
                "settingsStreaming.host.lastConnected",
                translate_vars! { "when" => when(last_seen) },
            )
        }),
    ];
    let said: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .collect();
    said.join(" · ")
}

#[component]
fn HostPart(
    enabled: bool,
    share_logins: bool,
    host: Option<StreamingHostStatus>,
    patch: EventHandler<SettingsPatch>,
) -> Element {
    let t = use_t();
    let busy = use_signal(|| false);
    let calls = HostCalls {
        busy,
        alive: use_alive(),
        t: t.clone(),
    };
    let pairing = host.as_ref().and_then(|host| host.pairing.clone());
    let locked_until = host
        .as_ref()
        .and_then(|host| host.locked_until.clone())
        .filter(|until| !until.is_empty());
    let now = use_now(pairing.is_some() || locked_until.is_some());
    let locked = locked_line(locked_until.as_deref(), now);

    let is_busy = busy();
    let listening = host.as_ref().is_some_and(|host| host.listening);
    let failed = host
        .as_ref()
        .is_some_and(|host| host.state == StreamingHostStatusState::Error);
    let error = host
        .as_ref()
        .filter(|_| failed)
        .and_then(|host| host.error.clone())
        .filter(|error| !error.is_empty());
    let sunshine = host.as_ref().map(|host| host.sunshine.clone());
    let sunshine_line = tool_line(
        sunshine.as_ref(),
        "Sunshine",
        &t.t("settingsStreaming.host.sunshineMissing"),
    );
    let sunshine_download = sunshine
        .as_ref()
        .filter(|tool| tool.state == StreamingToolStatusState::Downloading);
    let forwarding_line = port_forwarding_line(
        host.as_ref().map(|host| &host.port_forwarding),
        host.as_ref().map(|host| host.port),
    );
    let address = match &host {
        Some(host) => t.tv(
            "settingsStreaming.host.addressWithPort",
            translate_vars! {
                "address" => if host.lan_addresses.is_empty() {
                    t.t("settingsStreaming.host.notConnected")
                } else {
                    host.lan_addresses.join(", ")
                },
                "port" => host.port,
            },
        ),
        None => t.t("settingsStreaming.host.notConnected"),
    };
    let is_locked = locked.is_some();
    let pair_text = locked.unwrap_or_else(|| {
        t.t(if listening {
            "settingsStreaming.host.pair.description"
        } else if failed {
            "settingsStreaming.host.pair.afterProblem"
        } else {
            "settingsStreaming.host.pair.starting"
        })
    });
    let is_pairing = pairing.is_some();
    // The host service is enough: pairing (and ROM downloads) work while Sunshine is missing.
    let cannot_pair = is_busy || is_locked || !listening;
    let (pair_variant, pair_disabled) = if is_pairing {
        (ButtonVariant::Secondary, is_busy)
    } else {
        (ButtonVariant::Primary, cannot_pair)
    };
    let pair_icon = if is_pairing {
        rsx! { X {} }
    } else {
        busy_icon(is_busy, rsx! { KeyRound {} })
    };
    let no_controller_driver = host.as_ref().is_some_and(|host| !host.controller_driver);
    let streaming = host.as_ref().and_then(|host| host.streaming.clone());
    let clients = host
        .as_ref()
        .map(|host| host.clients.clone())
        .unwrap_or_default();

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsStreaming.host.title")} }
            Toggle {
                focus_key: fk(SECTION, "host"),
                icon: rsx! { Cast {} },
                label: t.t("settingsStreaming.host.enabled.label"),
                description: t.t("settingsStreaming.host.enabled.description"),
                checked: enabled,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        host_enabled: Some(v),
                        ..Default::default()
                    });
                },
            }
            if enabled {
                Toggle {
                    focus_key: fk(SECTION, "shareLogins"),
                    icon: rsx! { KeyRound {} },
                    label: t.t("settingsStreaming.host.shareLogins.label"),
                    description: t.t("settingsStreaming.host.shareLogins.description"),
                    checked: share_logins,
                    on_change: move |v: bool| {
                        patch_streaming(patch, StreamingSettingsPatch {
                            share_logins: Some(v),
                            ..Default::default()
                        });
                    },
                }
                if let Some(error) = error {
                    p { class: "settings-note settings-note--missing", "{error}" }
                }
                p { class: "settings-note", {firewall_hint()} }
                div { class: "settings-row",
                    span { class: "control__icon", Server {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label", "Sunshine" }
                        span { class: "settings-row__desc", aria_live: "polite", "{sunshine_line}" }
                        if let Some(tool) = sunshine_download {
                            ProgressBar {
                                percent: tool.percent,
                                label: t.t("settingsStreaming.host.sunshineDownload"),
                            }
                        }
                    }
                }
                div { class: "settings-row",
                    span { class: "control__icon", Globe {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label",
                            {t.t("settingsStreaming.host.portForwarding")}
                        }
                        span { class: "settings-row__desc", aria_live: "polite", "{forwarding_line}" }
                    }
                }
                div { class: "settings-row",
                    span { class: "control__icon", Network {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label", {t.t("settingsStreaming.host.address")} }
                        span { class: "settings-row__value", "{address}" }
                    }
                }
                div { class: "settings-row",
                    span { class: "control__icon", KeyRound {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label",
                            {t.t("settingsStreaming.host.pair.label")}
                        }
                        if let Some(pairing) = &pairing {
                            span {
                                class: "streaming-pin",
                                aria_label: t.tv(
                                    "settingsStreaming.host.pair.pinLabel",
                                    translate_vars! { "digits" => spaced_digits(&pairing.pin) },
                                ),
                                "{pairing.pin}"
                            }
                            span { class: "settings-row__desc", aria_live: "polite",
                                {t.tv(
                                    "settingsStreaming.host.pair.enterPin",
                                    translate_vars! { "time" => countdown(&pairing.expires_at, now) },
                                )}
                            }
                        } else {
                            span { class: "settings-row__desc", aria_live: "polite", "{pair_text}" }
                        }
                    }
                    div { class: "settings-row__actions",
                        // PORT-NOTE: one Button for both states. React kept the instance when the two branches of the
                        // original swapped; two rsx branches would remount it, and the focus on it would be lost.
                        Button {
                            focus_key: pair_toggle_key(),
                            variant: pair_variant,
                            icon: pair_icon,
                            aria_disabled: pair_disabled,
                            on_press: {
                                let calls = calls.clone();
                                move |_: ()| {
                                    if is_pairing {
                                        if !is_busy {
                                            calls.run("cancelStreamingPairing", async {
                                                api().cancel_streaming_pairing().await
                                            });
                                        }
                                    } else if !cannot_pair {
                                        calls.run("startStreamingPairing", async {
                                            api().start_streaming_pairing().await
                                        });
                                    }
                                }
                            },
                            {t.t(if is_pairing {
                                "settingsStreaming.host.pair.cancel"
                            } else {
                                "settingsStreaming.host.pair.showPin"
                            })}
                        }
                    }
                }
                if no_controller_driver {
                    div { class: "settings-row",
                        span { class: "control__icon", Gamepad2 {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {t.t("settingsStreaming.host.controllers.label")}
                            }
                            span { class: "settings-row__desc",
                                {t.t("settingsStreaming.host.controllers.description")}
                            }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "vigembus"),
                                variant: ButtonVariant::Ghost,
                                icon_right: rsx! { ExternalLink {} },
                                on_press: {
                                    let t = t.clone();
                                    move |_: ()| open_link(VIGEMBUS_URL, &t)
                                },
                                {t.t("settingsStreaming.host.controllers.get")}
                            }
                        }
                    }
                }
                if let Some(streaming) = streaming {
                    div { class: "settings-row",
                        span { class: "control__icon", MonitorPlay {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {t.t("settingsStreaming.host.nowStreaming")}
                            }
                            span { class: "settings-row__value",
                                {t.tv(
                                    "settingsStreaming.host.streamingTo",
                                    translate_vars! {
                                        "title" => streaming.title,
                                        "client" => streaming.client_name,
                                    },
                                )}
                            }
                        }
                    }
                }
                div { class: "streaming-subtitle", {t.t("settingsStreaming.host.paired")} }
                if !clients.is_empty() {
                    div { class: "settings-card",
                        for client in clients.iter() {
                            div { key: "{client.id}", class: "settings-row",
                                span { class: "control__icon", Laptop {} }
                                div { class: "settings-row__text",
                                    span { class: "settings-row__label", "{client.name}" }
                                    span { class: "settings-row__desc", {client_line(client, &t)} }
                                }
                                div { class: "settings-row__actions",
                                    Button {
                                        focus_key: fk(SECTION, &format!("client:{}", client.id)),
                                        variant: ButtonVariant::Ghost,
                                        icon: rsx! { Trash2 {} },
                                        on_press: {
                                            let calls = calls.clone();
                                            let client = client.clone();
                                            move |_: ()| calls.remove_client(&client)
                                        },
                                        {t.t("settingsStreaming.host.remove")}
                                    }
                                }
                            }
                        }
                    }
                } else {
                    p { class: "settings-note", {t.t("settingsStreaming.host.noClients")} }
                }
            }
        }
    }
}

/// "1234" as "1 2 3 4", so a screen reader says the digits one by one.
fn spaced_digits(pin: &str) -> String {
    let digits: Vec<String> = pin.chars().map(String::from).collect();
    digits.join(" ")
}

// ---------------------------------------------------------------------------
// This PC as client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddMode {
    Closed,
    Find,
    Address,
}

/// Ask before forgetting a paired host.
fn remove_host(host: &PairedHost, t: &T) {
    let id = host.id.clone();
    let failed = t.t("settingsStreaming.client.removeHost.failed");
    UI_STORE.open_modal(Modal::Confirm {
        title: t.tv(
            "settingsStreaming.client.removeHost.title",
            translate_vars! { "name" => &host.name },
        ),
        message: t.tv(
            "settingsStreaming.client.removeHost.message",
            translate_vars! { "name" => &host.name },
        ),
        confirm_label: Some(t.t("settingsStreaming.client.removeHost.confirm")),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_checked| {
            let id = id.clone();
            let failed = failed.clone();
            rt::spawn_detached(async move {
                match api().remove_streaming_host(&id).await {
                    Ok(next) => set_status(next),
                    Err(err) => {
                        LOG.error(format_args!("removeStreamingHost failed: {err}"));
                        toast_error(&error_text(&err, || failed));
                    }
                }
            });
        }),
    });
}

// PORT-NOTE: where a promise of the original moved the focus (setFocus) after the section had closed, the port leaves
// the focus where it is: the field it named is gone.
#[component]
fn ClientPart(
    settings: StreamingSettings,
    status: Option<StreamingStatus>,
    patch: EventHandler<SettingsPatch>,
) -> Element {
    let t = use_t();
    let alive = use_alive();
    let mut mode = use_signal(|| AddMode::Closed);
    let mut finding = use_signal(|| false);
    let mut found = use_signal(|| None::<Vec<DiscoveredHost>>);
    let mut address = use_signal(String::new);
    let mut pin = use_signal(String::new);
    let mut pairing = use_signal(|| false);
    // The last pairing failure, kept under the PIN field after its toast fades (wrong or expired PIN).
    let mut pair_error = use_signal(|| None::<String>);
    let mut refreshing = use_signal(|| false);
    // Focus moves once the field it targets has mounted (opening "Enter address" mounts both fields), so the request
    // waits for the render that the same handler's mode change causes.
    let mut focus_to = use_ref(|| None::<String>);
    use_effect_every_render(move || {
        let wanted = focus_to.replace(None);
        if let Some(key) = wanted {
            set_focus(&key);
        }
    });
    let hosts = status
        .as_ref()
        .map(|status| status.client.hosts.clone())
        .unwrap_or_default();
    let has_hosts = !hosts.is_empty();
    let moonlight = status.as_ref().map(|status| &status.client.moonlight);

    let find = use_callback({
        let (t, alive) = (t.clone(), alive.clone());
        move |_: ()| {
            mode.set(AddMode::Find);
            finding.set(true);
            found.set(None);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                match api().find_streaming_hosts().await {
                    Ok(hosts) => alive.set(found, Some(hosts)),
                    Err(err) => {
                        LOG.error(format_args!("findStreamingHosts failed: {err}"));
                        toast_error(&error_text(&err, || {
                            t.t("settingsStreaming.client.findFailed")
                        }));
                        alive.set(found, Some(Vec::new()));
                    }
                }
                alive.set(finding, false);
            });
        }
    });

    let choose = use_callback(move |host: DiscoveredHost| {
        address.set(if host.port != 0 {
            format!("{}:{}", host.address, host.port)
        } else {
            host.address
        });
        mode.set(AddMode::Address);
        pin.set(String::new());
        pair_error.set(None);
        focus_to.set(Some(pin_key()));
    });

    // The first-start prompt picked a host: its address is in the pair form (handled once per request).
    // PORT-NOTE: the original did this while rendering, which a signal must not (UI_PORTING.md, pitfall 3); here it is
    // an effect, so the form shows one render later.
    let pairing_request = use_ui_store(|s| s.pairing_request.clone());
    let mut handled_pairing = use_signal(|| None);
    use_effect_with(
        pairing_request.map(|request| (request.n, request.address)),
        move |request| {
            let Some((n, wanted)) = request else { return };
            if *handled_pairing.peek() == Some(*n) {
                return;
            }
            handled_pairing.set(Some(*n));
            address.set(wanted.clone());
            mode.set(AddMode::Address);
            pin.set(String::new());
            pair_error.set(None);
        },
    );
    // Then focus goes to the PIN, once the form has mounted.
    use_effect_with(handled_pairing(), move |handled| {
        if handled.is_none() {
            return no_cleanup();
        }
        UI_STORE.clear_pairing_request();
        // After the Settings modal's own first focus (it opened with this request).
        let timer = rt::set_timeout(300, || set_focus(&pin_key()));
        cleanup(move || rt::clear_timeout(timer))
    });

    // Close the pair form; focus lands on "Enter address" instead of jumping with the unmounted button.
    let close_form = use_callback(move |_: ()| {
        focus_to.set(Some(enter_address_key()));
        mode.set(AddMode::Closed);
        pin.set(String::new());
        pair_error.set(None);
    });

    // The PIN comes in as an argument where the field submits it (its Done sets the field and submits at once), else
    // it is the field's.
    let pair = use_callback({
        let (t, alive) = (t.clone(), alive.clone());
        move |pin_value: Option<String>| {
            if pairing() {
                return;
            }
            let pin_value = pin_value.unwrap_or_else(|| pin());
            let wanted = js_trim(&address()).to_string();
            if wanted.is_empty() {
                toast_error(&t.t("settingsStreaming.client.enterAddress"));
                set_focus(&address_key());
                return;
            }
            if pin_value.chars().count() != 4 {
                toast_error(&t.t("settingsStreaming.client.enterPin"));
                set_focus(&pin_key());
                return;
            }
            pairing.set(true);
            pair_error.set(None);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                match api().pair_streaming_host(&wanted, &pin_value).await {
                    Ok(host) => {
                        UI_STORE.toast(
                            &t.tv(
                                "settingsStreaming.client.paired",
                                translate_vars! { "name" => host.name },
                            ),
                            Some(ToastKind::Success),
                            None,
                        );
                        if alive.get() {
                            close_form.call(());
                            found.set(None);
                            address.set(String::new());
                        }
                        load_streaming();
                    }
                    Err(err) => {
                        LOG.warn(format_args!("pairStreamingHost failed: {err}"));
                        let text = error_text(&err, || t.t("settingsStreaming.client.pairFailed"));
                        UI_STORE.toast(&text, Some(ToastKind::Error), Some(8000));
                        if alive.get() {
                            pair_error.set(Some(text));
                            pin.set(String::new());
                            // Straight back to the PIN for the next try.
                            set_focus(&pin_key());
                        }
                    }
                }
                alive.set(pairing, false);
            });
        }
    });

    // Back closes the open pair form (or the list of found computers) first, not the whole of Settings.
    use_action_handlers(
        on_back(move || {
            let key = focused_key().unwrap_or_default();
            let in_form = [
                address_key(),
                pin_key(),
                fk(SECTION, "pair"),
                fk(SECTION, "pairClose"),
            ]
            .contains(&key)
                || key.starts_with(&fk(SECTION, "found:"));
            if !in_form {
                return false;
            }
            close_form.call(());
            true
        }),
        Some(mode() != AddMode::Closed),
    );

    // A paired host's internet address (to reach it from another network), edited in place under its row.
    let mut editing_host = use_signal(|| None::<String>);
    let mut wan_text = use_signal(String::new);
    let mut saving_wan = use_signal(|| false);
    let toggle_address = use_callback(move |host: PairedHost| {
        let editing = editing_host.peek().as_deref() == Some(host.id.as_str());
        if editing {
            editing_host.set(None);
            return;
        }
        editing_host.set(Some(host.id));
        wan_text.set(host.wan_address.unwrap_or_default());
        focus_to.set(Some(wan_key()));
    });
    let save_address = use_callback({
        let (t, alive) = (t.clone(), alive.clone());
        move |host: PairedHost| {
            if saving_wan() {
                return;
            }
            saving_wan.set(true);
            // PORT-NOTE: the text as it is now. The original read its render's, so Done on the on-screen keyboard (which
            // sets the field and submits at once) saved the address from before the edit.
            let wanted = js_trim(&wan_text()).to_string();
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                let new_address = (!wanted.is_empty()).then_some(wanted.as_str());
                match api()
                    .set_streaming_host_address(&host.id, new_address)
                    .await
                {
                    Ok(next) => {
                        set_status(next);
                        if alive.get() {
                            editing_host.set(None);
                            set_focus(&fk(SECTION, &format!("host-wan:{}", host.id)));
                        }
                        let saved = match new_address {
                            Some(address) => t.tv(
                                "settingsStreaming.client.wan.saved",
                                translate_vars! { "name" => &host.name, "address" => address },
                            ),
                            None => t.tv(
                                "settingsStreaming.client.wan.cleared",
                                translate_vars! { "name" => &host.name },
                            ),
                        };
                        UI_STORE.toast(&saved, Some(ToastKind::Success), None);
                    }
                    Err(err) => {
                        LOG.error(format_args!("setStreamingHostAddress failed: {err}"));
                        toast_error(&error_text(&err, || {
                            t.t("settingsStreaming.client.wan.failed")
                        }));
                    }
                }
                alive.set(saving_wan, false);
            });
        }
    });

    // Back from the internet address field closes it, back onto its host's button (as the pair form closes).
    use_action_handlers(
        on_back(move || {
            let key = focused_key().unwrap_or_default();
            let Some(host) = editing_host() else {
                return false;
            };
            if key != wan_key() && !key.starts_with(&fk(SECTION, "host-wan-save:")) {
                return false;
            }
            let mut editing_host = editing_host;
            editing_host.set(None);
            set_focus(&fk(SECTION, &format!("host-wan:{host}")));
            true
        }),
        Some(editing_host.read().is_some()),
    );

    let refresh = {
        let alive = alive.clone();
        move |_: ()| {
            if !has_hosts || refreshing() {
                return;
            }
            refreshing.set(true);
            let alive = alive.clone();
            rt::spawn_detached(async move {
                STREAMING_STORE.refresh_remote().await;
                alive.set(refreshing, false);
            });
        }
    };

    let found_hosts = if mode() == AddMode::Find && !finding() {
        found()
    } else {
        None
    };
    let any_found = found_hosts.as_ref().is_some_and(|hosts| !hosts.is_empty());
    let unpaired = found_hosts.map(|hosts| {
        hosts
            .into_iter()
            .filter(|host| !host.paired)
            .collect::<Vec<_>>()
    });
    let bitrate = if BITRATE_VALUES.contains(&settings.bitrate_kbps) {
        settings.bitrate_kbps
    } else {
        0
    };
    let is_finding = finding();
    let is_pairing = pairing();
    let is_saving_wan = saving_wan();
    let is_refreshing = refreshing();
    let editing = editing_host();
    let moonlight_line = tool_line(
        moonlight,
        "Moonlight",
        &t.t("settingsStreaming.client.moonlightMissing"),
    );
    let moonlight_download =
        moonlight.filter(|tool| tool.state == StreamingToolStatusState::Downloading);

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsStreaming.client.title")} }
            if has_hosts {
                div { class: "settings-card",
                    for host in hosts.iter() {
                        div { key: "{host.id}", class: "settings-row",
                            span { class: "control__icon", Monitor {} }
                            div { class: "settings-row__text",
                                span { class: "settings-row__label",
                                    "{host.name}"
                                    if host.online {
                                        Chip { accent: true, class: "settings-row__chip",
                                            {t.t("settingsStreaming.client.online")}
                                        }
                                    } else {
                                        Chip { class: "settings-row__chip",
                                            {t.t("settingsStreaming.client.offline")}
                                        }
                                    }
                                }
                                span { class: "settings-row__desc", {host_line(host, None)} }
                                if settings.sync_emulation {
                                    if let Some(line) = emulation_sync_line(host.emulation_sync.as_ref(), None) {
                                        span { class: "settings-row__desc", "{line}" }
                                    }
                                }
                            }
                            div { class: "settings-row__actions",
                                Button {
                                    focus_key: fk(SECTION, &format!("host-wan:{}", host.id)),
                                    variant: ButtonVariant::Ghost,
                                    icon: rsx! { Globe {} },
                                    on_press: {
                                        let host = host.clone();
                                        move |_: ()| toggle_address.call(host.clone())
                                    },
                                    {t.t("settingsStreaming.client.wan.button")}
                                }
                                Button {
                                    focus_key: fk(SECTION, &format!("host:{}", host.id)),
                                    variant: ButtonVariant::Ghost,
                                    icon: rsx! { Trash2 {} },
                                    on_press: {
                                        let (host, t) = (host.clone(), t.clone());
                                        move |_: ()| remove_host(&host, &t)
                                    },
                                    {t.t("settingsStreaming.client.remove")}
                                }
                            }
                            if editing.as_deref() == Some(host.id.as_str()) {
                                div { class: "streaming-pair streaming-pair--wan",
                                    TextField {
                                        focus_key: wan_key(),
                                        class: "streaming-pair__address",
                                        label: t.tv(
                                            "settingsStreaming.client.wan.label",
                                            translate_vars! { "name" => &host.name },
                                        ),
                                        placeholder: t.t("settingsStreaming.client.wan.placeholder"),
                                        osk_title: t.tv(
                                            "settingsStreaming.client.wan.oskTitle",
                                            translate_vars! { "name" => &host.name },
                                        ),
                                        value: wan_text(),
                                        on_change: move |value: String| wan_text.set(value),
                                        on_submit: {
                                            let host = host.clone();
                                            move |_: String| save_address.call(host.clone())
                                        },
                                    }
                                    div { class: "streaming-pair__actions",
                                        Button {
                                            focus_key: fk(SECTION, &format!("host-wan-save:{}", host.id)),
                                            variant: ButtonVariant::Primary,
                                            icon: busy_icon(is_saving_wan, rsx! { Check {} }),
                                            on_press: {
                                                let host = host.clone();
                                                move |_: ()| save_address.call(host.clone())
                                            },
                                            aria_disabled: is_saving_wan,
                                            {t.t("settingsStreaming.client.wan.save")}
                                        }
                                    }
                                    p { class: "settings-note",
                                        {t.tv(
                                            "settingsStreaming.client.wan.note",
                                            translate_vars! { "name" => &host.name },
                                        )}
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                p { class: "settings-note", {t.t("settingsStreaming.client.noHosts")} }
            }
            div { class: "settings-row",
                span { class: "control__icon", Plus {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsStreaming.client.add.label")} }
                    span { class: "settings-row__desc",
                        {t.t("settingsStreaming.client.add.description")}
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "find"),
                        icon: busy_icon(is_finding, rsx! { Search {} }),
                        aria_disabled: is_finding,
                        on_press: move |_: ()| {
                            if !is_finding {
                                find.call(());
                            }
                        },
                        {t.t("settingsStreaming.client.add.find")}
                    }
                    Button {
                        focus_key: enter_address_key(),
                        variant: ButtonVariant::Ghost,
                        on_press: move |_: ()| {
                            if mode() == AddMode::Address {
                                set_focus(&address_key());
                                return;
                            }
                            focus_to.set(Some(address_key()));
                            mode.set(AddMode::Address);
                        },
                        {t.t("settingsStreaming.client.add.enterAddress")}
                    }
                }
            }
            if let Some(unpaired) = unpaired {
                if !unpaired.is_empty() {
                    div { class: "settings-card",
                        for host in unpaired.iter() {
                            div { key: "{host.id}", class: "settings-row",
                                span { class: "control__icon", Monitor {} }
                                div { class: "settings-row__text",
                                    span { class: "settings-row__label", "{host.name}" }
                                    span { class: "settings-row__desc", "{host.address}" }
                                }
                                div { class: "settings-row__actions",
                                    Button {
                                        focus_key: fk(SECTION, &format!("found:{}", host.id)),
                                        variant: ButtonVariant::Primary,
                                        on_press: {
                                            let host = host.clone();
                                            move |_: ()| choose.call(host.clone())
                                        },
                                        {t.t("settingsStreaming.client.pair")}
                                    }
                                }
                            }
                        }
                    }
                } else {
                    p { class: "settings-note",
                        {t.t(if any_found {
                            "settingsStreaming.client.allPaired"
                        } else {
                            "settingsStreaming.client.noneFound"
                        })}
                    }
                }
            }
            if mode() == AddMode::Address {
                div { class: "streaming-pair",
                    TextField {
                        focus_key: address_key(),
                        class: "streaming-pair__address",
                        label: t.t("settingsStreaming.client.hostAddress"),
                        placeholder: "192.168.1.20",
                        osk_title: t.t("settingsStreaming.client.hostAddressOsk"),
                        value: address(),
                        on_change: move |value: String| address.set(value),
                        on_submit: move |_: String| set_focus(&pin_key()),
                    }
                    TextField {
                        focus_key: pin_key(),
                        class: "streaming-pair__pin",
                        label: t.t("settingsStreaming.client.pin"),
                        placeholder: "0000",
                        osk_title: t.t("settingsStreaming.client.pinOsk"),
                        value: pin(),
                        on_change: move |value: String| pin.set(pin_input(&value)),
                        on_submit: move |value: String| pair.call(Some(pin_input(&value))),
                    }
                    if let Some(pair_error) = pair_error() {
                        p {
                            class: "settings-note settings-note--missing streaming-pair__error",
                            role: "alert",
                            "{pair_error}"
                        }
                    }
                    div { class: "streaming-pair__actions",
                        Button {
                            focus_key: fk(SECTION, "pair"),
                            variant: ButtonVariant::Primary,
                            icon: busy_icon(is_pairing, rsx! { KeyRound {} }),
                            aria_disabled: is_pairing,
                            on_press: move |_: ()| pair.call(None),
                            {t.t("settingsStreaming.client.pair")}
                        }
                        Button {
                            focus_key: fk(SECTION, "pairClose"),
                            variant: ButtonVariant::Ghost,
                            on_press: close_form,
                            {t.t("settingsStreaming.client.cancel")}
                        }
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", MonitorPlay {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", "Moonlight" }
                    span { class: "settings-row__desc", aria_live: "polite", "{moonlight_line}" }
                    if let Some(tool) = moonlight_download {
                        ProgressBar {
                            percent: tool.percent,
                            label: t.t("settingsStreaming.client.moonlightDownload"),
                        }
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "refresh"),
                        variant: ButtonVariant::Ghost,
                        icon: busy_icon(is_refreshing, rsx! { RefreshCw {} }),
                        aria_disabled: is_refreshing || !has_hosts,
                        on_press: refresh,
                        {t.t("settingsStreaming.client.refreshGames")}
                    }
                }
            }
            Toggle {
                focus_key: fk(SECTION, "showHostGames"),
                icon: rsx! { Library {} },
                label: t.t("settingsStreaming.client.showHostGames.label"),
                description: t.t("settingsStreaming.client.showHostGames.description"),
                checked: settings.show_host_games,
                on_change: move |v: bool| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        show_host_games: Some(v),
                        ..Default::default()
                    });
                },
            }
            SelectField {
                focus_key: fk(SECTION, "resolution"),
                icon: rsx! { Monitor {} },
                label: t.t("settingsStreaming.client.resolution.label"),
                description: t.t("settingsStreaming.client.resolution.description"),
                value: settings.resolution,
                options: resolutions(&t),
                on_change: move |v: StreamResolution| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        resolution: Some(v),
                        ..Default::default()
                    });
                },
            }
            SelectField {
                focus_key: fk(SECTION, "fps"),
                icon: rsx! { Timer {} },
                label: t.t("settingsStreaming.client.fps"),
                value: settings.fps,
                options: frame_rates(),
                on_change: move |v: i64| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        fps: Some(v),
                        ..Default::default()
                    });
                },
            }
            SelectField {
                focus_key: fk(SECTION, "bitrate"),
                icon: rsx! { Gauge {} },
                label: t.t("settingsStreaming.client.bitrate.label"),
                description: t.t("settingsStreaming.client.bitrate.description"),
                value: bitrate,
                options: bitrates(&t),
                on_change: move |v: i64| {
                    patch_streaming(patch, StreamingSettingsPatch {
                        bitrate_kbps: Some(v),
                        ..Default::default()
                    });
                },
            }
        }
    }
}
