//! Settings › About: the port of About.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::gmr::{GMR_LICENSE_URL, GMR_SITE_URL, UVL_URL};
use playout_shared::peerparty::PEERPARTY_REPO_URL;
use playout_shared::translate_vars;
use playout_shared::types::{AppInfo, PlayOutEvent, PlayOutEventName, UpdateStatus};

use super::super::common::{fk, SectionProps, LOG};
use super::alive::use_alive;
use crate::api::client::api;
use crate::api_ctx;
use crate::components::button::{Button, ButtonVariant};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::simple::{SI_DISCORD, SI_KOFI};
use crate::icons::{Bug, Download, ExternalLink, FolderOpen, Info, RefreshCw, RotateCw};
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::updates::{update_view, UpdateAction, UpdateProgress};
use crate::react::*;
use crate::rt;
use crate::state::ui::{Modal, SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::About;

/// One more link of a credit.
struct CreditLink {
    id: &'static str,
    label: String,
    url: &'static str,
}

struct Credit {
    id: &'static str,
    name: &'static str,
    url: &'static str,
    text: String,
    /// More links of the credit (a data source, its licence), after the website's.
    more: Vec<CreditLink>,
}

/// The projects and services PlayOut builds on; their text in the current language (built per render, never kept).
fn credits(t: &T) -> Vec<Credit> {
    let credit =
        |id: &'static str, name: &'static str, url: &'static str, text: &'static str| Credit {
            id,
            name,
            url,
            text: t.t(text),
            more: Vec::new(),
        };
    vec![
        credit(
            "esde",
            "ES-DE",
            "https://es-de.org/",
            "settingsAbout.credits.esde",
        ),
        credit(
            "playnite",
            "Playnite",
            "https://playnite.link/",
            "settingsAbout.credits.playnite",
        ),
        credit(
            "xbox-wake",
            "Windows11-Xbox-Controller-Wake",
            "https://github.com/socalit/Windows11-Xbox-Controller-Wake",
            "settingsAbout.credits.xboxWake",
        ),
        credit(
            "peerparty",
            "PeerParty",
            PEERPARTY_REPO_URL,
            "settingsAbout.credits.peerparty",
        ),
        credit(
            "xisosharp",
            "XISOSharp & CHDSharp",
            "https://github.com/purelogiccode/XISOSharp",
            "settingsAbout.credits.xisosharp",
        ),
        credit(
            "steamgriddb",
            "SteamGridDB",
            "https://www.steamgriddb.com/",
            "settingsAbout.credits.steamgriddb",
        ),
        credit(
            "igdb",
            "IGDB",
            "https://www.igdb.com/",
            "settingsAbout.credits.igdb",
        ),
        Credit {
            // CC BY-NC 4.0: the data's source and the licence, linked.
            more: vec![
                CreditLink {
                    id: "uvl",
                    label: t.t("settingsAbout.credits.gmrData"),
                    url: UVL_URL,
                },
                CreditLink {
                    id: "license",
                    label: t.t("settingsAbout.credits.gmrLicense"),
                    url: GMR_LICENSE_URL,
                },
            ],
            ..credit(
                "gmr",
                "Game Mag Ratings",
                GMR_SITE_URL,
                "settingsAbout.credits.gmr",
            )
        },
        credit(
            "screenscraper",
            "ScreenScraper",
            "https://www.screenscraper.fr/",
            "settingsAbout.credits.screenscraper",
        ),
        credit(
            "thegamesdb",
            "TheGamesDB",
            "https://thegamesdb.net/",
            "settingsAbout.credits.thegamesdb",
        ),
        credit(
            "steam",
            "Steam",
            "https://steamcommunity.com/dev",
            "settingsAbout.credits.steam",
        ),
        credit(
            "hltb",
            "HowLongToBeat",
            "https://howlongtobeat.com/",
            "settingsAbout.credits.hltb",
        ),
        credit(
            "simple-icons",
            "Simple Icons & Lucide",
            "https://simpleicons.org/",
            "settingsAbout.credits.simpleIcons",
        ),
    ]
}

/// The links at the bottom (built per render: one label is translated).
fn links(t: &T) -> Vec<CreditLink> {
    vec![
        CreditLink {
            id: "esde",
            label: "ES-DE".to_string(),
            url: "https://es-de.org/",
        },
        CreditLink {
            id: "playnite",
            label: "Playnite".to_string(),
            url: "https://playnite.link/",
        },
        CreditLink {
            id: "retroarch",
            label: "RetroArch".to_string(),
            url: "https://www.retroarch.com/",
        },
        CreditLink {
            id: "lucide",
            label: t.t("settingsAbout.links.lucide"),
            url: "https://lucide.dev/",
        },
    ]
}

/// PlayOut's author's Ko-fi page (donations).
pub const KOFI_URL: &str = "https://ko-fi.com/jeremyb";
/// PlayOut's Discord server.
pub const DISCORD_URL: &str = "https://discord.gg/Cxj8cBTP6";
/// A new issue on PlayOut's GitHub repository: bug reports and feedback.
pub const ISSUES_URL: &str = "https://github.com/jeremybris/PlayOut/issues/new";

/// A Simple Icons brand mark in the current text colour.
#[component]
fn BrandMark(path: &'static str) -> Element {
    rsx! {
        svg { view_box: "0 0 24 24", fill: "currentColor", "aria-hidden": "true",
            path { d: path }
        }
    }
}

/// `UPDATE_ICONS[action]`.
fn update_icon(action: UpdateAction) -> Element {
    match action {
        UpdateAction::Check => rsx! { RefreshCw {} },
        UpdateAction::Download => rsx! { Download {} },
        UpdateAction::Install => rsx! { RotateCw {} },
        UpdateAction::Release => rsx! { ExternalLink {} },
    }
}

/// How long after the update button changes step it ignores presses (the previous press still held or repeated).
const STEP_GUARD_MS: i64 = 1500;

/// The update check, its one button and the progress bar of the update under way. Each step is its own press, and
/// installing (PlayOut closes) is asked first: an update never installs from the button alone.
#[component]
fn UpdateRow(open_external: EventHandler<String>) -> Element {
    let t = use_t();
    let alive = use_alive();
    let mut status = use_signal(|| None::<UpdateStatus>);
    // When the button last changed what it does: a press within STEP_GUARD_MS of that is the one before it still held
    // or repeated, so it does not take the next step (check, download and install from one held button).
    let mut step_at = use_ref(|| 0_i64);
    let view = status.read().as_ref().map(update_view);
    let action = view.as_ref().and_then(|view| view.action);
    use_effect_with(action, move |_| step_at.set(rt::date_now()));

    // The service outlives this tab: a download under way shows its progress when the user comes back.
    use_mount(move || {
        let off = api_ctx::on(PlayOutEventName::UpdateStatus, move |event| {
            if let PlayOutEvent::UpdateStatus(next) = event {
                let mut status = status;
                set_if_changed(&mut status, Some(next.clone()));
            }
        });
        let task = rt::spawn_detached(async move {
            match api().get_update_status().await {
                Ok(current) => {
                    // An event that came first is newer.
                    if status.peek().is_none() {
                        status.set(Some(current));
                    }
                }
                Err(err) => LOG.error(format_args!("getUpdateStatus failed: {err}")),
            }
        });
        move || {
            task.cancel();
            off();
        }
    });

    let on_press = {
        let t = t.clone();
        move |_: ()| {
            let Some(current) = status.peek().clone() else {
                return;
            };
            let Some(action) = action else { return };
            if rt::date_now() - step_at() < STEP_GUARD_MS {
                return;
            }
            // One step of the update: what it answers is the new status, what it fails with a toast.
            let step = {
                let alive = alive.clone();
                move |action: UpdateAction| {
                    let alive = alive.clone();
                    rt::spawn_detached(async move {
                        let answered = match action {
                            UpdateAction::Install => api().install_update().await,
                            UpdateAction::Check => api().check_for_updates().await,
                            UpdateAction::Download | UpdateAction::Release => {
                                api().download_update().await
                            }
                        };
                        match answered {
                            Ok(next) => alive.set(status, Some(next)),
                            Err(err) => {
                                LOG.error(format_args!("update {action} failed: {err}"));
                                UI_STORE.toast(
                                    &ipc_error_message(&err),
                                    Some(ToastKind::Error),
                                    None,
                                );
                            }
                        }
                    });
                }
            };
            match action {
                UpdateAction::Release => open_external.call(current.release_url),
                UpdateAction::Install => {
                    // Never from the button alone: PlayOut closes and installs with nothing on screen, so the user
                    // says so first (Not now focused first, so a held or repeated press lands there) and is told not
                    // to restart meanwhile.
                    UI_STORE.open_modal(Modal::Confirm {
                        title: t.tv(
                            "settingsAbout.install.confirmTitle",
                            translate_vars! { "version" => current.version.unwrap_or_default() },
                        ),
                        message: t.t("settingsAbout.install.confirmMessage"),
                        confirm_label: Some(t.t("settingsAbout.install.confirmInstall")),
                        cancel_label: Some(t.t("settingsAbout.install.confirmLater")),
                        danger: Some(true),
                        option: None,
                        on_confirm: Rc::new(move |_checked| step(UpdateAction::Install)),
                    });
                }
                UpdateAction::Check | UpdateAction::Download => step(action),
            }
        }
    };

    let progress = view.as_ref().and_then(|view| view.progress);
    let text = view.as_ref().map_or_else(
        || t.t("settingsAbout.install.loading"),
        |view| view.text.clone(),
    );
    let label = view.as_ref().map_or_else(
        || t.t("settingsAbout.install.check"),
        |view| view.label.clone(),
    );
    let bar = progress.map(|progress| {
        let percent = match progress {
            UpdateProgress::Percent(percent) => Some(percent),
            UpdateProgress::Indeterminate => None,
        };
        rsx! {
            span {
                class: cx!(
                    "update-progress",
                    percent.is_none().then_some("update-progress--indeterminate")
                ),
                style: percent.map(|percent| format!("--p: {percent};")),
                role: "progressbar",
                aria_label: t.t("settingsAbout.install.progress"),
                aria_valuenow: percent.map(|percent| js_round(percent).to_string()),
                aria_valuemin: "0",
                aria_valuemax: "100",
            }
        }
    });
    let variant = match action {
        Some(UpdateAction::Download | UpdateAction::Install) => ButtonVariant::Primary,
        _ => ButtonVariant::Secondary,
    };
    rsx! {
        div { class: "settings-row",
            span { class: "control__icon", RefreshCw {} }
            div { class: "settings-row__text",
                span { class: "settings-row__label", {t.t("settingsAbout.install.updates")} }
                span { class: "settings-row__desc", aria_live: "polite", "{text}" }
                {bar}
            }
            div { class: "settings-row__actions",
                Button {
                    focus_key: fk(SECTION, "update"),
                    variant,
                    icon: update_icon(action.unwrap_or(UpdateAction::Check)),
                    aria_disabled: action.is_none(),
                    on_press,
                    "{label}"
                }
            }
        }
    }
}

/// App name and version, updates, data folder, attributions and links.
#[component]
pub fn AboutSection(_props: SectionProps) -> Element {
    let t = use_t();
    let mut info = use_signal(|| None::<AppInfo>);
    let mut info_error = use_signal(|| false);

    use_mount(move || {
        let task = rt::spawn_detached(async move {
            match api().get_app_info().await {
                Ok(next) => info.set(Some(next)),
                Err(err) => {
                    LOG.error(format_args!("getAppInfo failed: {err}"));
                    info_error.set(true);
                }
            }
        });
        move || task.cancel()
    });

    let open_external = use_callback({
        let t = t.clone();
        move |url: String| {
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_external(&url).await {
                    LOG.error(format_args!("openExternal failed: {err}"));
                    UI_STORE.toast(
                        &t.t("settingsAbout.toasts.linkFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    });
    let open_url = move |url: &'static str| open_external.call(url.to_string());

    let open_data = {
        let t = t.clone();
        move |_: ()| {
            let Some(path) = info.peek().as_ref().map(|info| info.user_data_path.clone()) else {
                return;
            };
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_path(&path).await {
                    LOG.error(format_args!("openPath failed: {err}"));
                    UI_STORE.toast(
                        &t.t("settingsAbout.toasts.dataFolderFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    };

    let info = info();
    let lead = match &info {
        Some(info) => t.tv(
            if info.is_packaged {
                "settingsAbout.version"
            } else {
                "settingsAbout.versionDev"
            },
            translate_vars! {
                "name" => &info.name,
                "version" => &info.version,
                "platform" => &info.platform,
            },
        ),
        None if info_error() => t.t("settingsAbout.versionUnavailable"),
        None => t.t("settingsAbout.versionLoading"),
    };
    let user_data_path = info.map(|info| info.user_data_path);
    let data_text = user_data_path.clone().unwrap_or_else(|| "—".to_string());
    let no_info = user_data_path.is_none();

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsAbout.title")} }
                p { class: "settings-section__lead", "{lead}" }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAbout.support.title")} }
            div { class: "settings-row",
                span { class: "control__icon", BrandMark { path: SI_KOFI.path } }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsAbout.support.kofi")} }
                    span { class: "settings-row__desc", {t.t("settingsAbout.support.kofiDescription")} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "kofi"),
                        variant: ButtonVariant::Primary,
                        icon: rsx! { BrandMark { path: SI_KOFI.path } },
                        on_press: move |_: ()| open_url(KOFI_URL),
                        {t.t("settingsAbout.support.donate")}
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", BrandMark { path: SI_DISCORD.path } }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsAbout.support.discord")} }
                    span { class: "settings-row__desc", {t.t("settingsAbout.support.discordDescription")} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "discord"),
                        icon: rsx! { BrandMark { path: SI_DISCORD.path } },
                        on_press: move |_: ()| open_url(DISCORD_URL),
                        {t.t("settingsAbout.support.join")}
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", Bug {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsAbout.support.feedback")} }
                    span { class: "settings-row__desc", {t.t("settingsAbout.support.feedbackDescription")} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "feedback"),
                        icon: rsx! { Bug {} },
                        on_press: move |_: ()| open_url(ISSUES_URL),
                        {t.t("settingsAbout.support.report")}
                    }
                }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAbout.install.title")} }
            UpdateRow { open_external }
            div { class: "settings-row",
                span { class: "control__icon", Info {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsAbout.install.dataFolder")} }
                    span { class: "settings-row__value", title: user_data_path, "{data_text}" }
                    span { class: "settings-row__desc", {t.t("settingsAbout.install.dataFolderDescription")} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "data"),
                        icon: rsx! { FolderOpen {} },
                        disabled: no_info,
                        on_press: open_data,
                        {t.t("settingsAbout.install.openFolder")}
                    }
                }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAbout.credits.title")} }
            p { class: "settings-note", {t.t("settingsAbout.credits.note")} }
            div { class: "credits",
                for Credit { id , name , url , text , more } in credits(&t) {
                    div { key: "{id}", class: "credit",
                        div { class: "credit__head",
                            span { class: "credit__name", "{name}" }
                            Button {
                                focus_key: fk(SECTION, &format!("credit:{id}")),
                                variant: ButtonVariant::Ghost,
                                icon_right: rsx! { ExternalLink {} },
                                on_press: move |_: ()| open_url(url),
                                aria_label: t.tv("settingsAbout.credits.websiteLabel", translate_vars! { "name" => name }),
                                {t.t("settingsAbout.credits.website")}
                            }
                            for link in more {
                                Button {
                                    key: "{link.id}",
                                    focus_key: fk(SECTION, &format!("credit:{id}:{}", link.id)),
                                    variant: ButtonVariant::Ghost,
                                    icon_right: rsx! { ExternalLink {} },
                                    on_press: move |_: ()| open_url(link.url),
                                    "{link.label}"
                                }
                            }
                        }
                        p { class: "credit__text", "{text}" }
                    }
                }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsAbout.links.title")} }
            div { class: "shortcuts",
                for link in links(&t) {
                    Button {
                        key: "{link.id}",
                        focus_key: fk(SECTION, &format!("link:{}", link.id)),
                        icon_right: rsx! { ExternalLink {} },
                        on_press: move |_: ()| open_url(link.url),
                        "{link.label}"
                    }
                }
            }
        }
    }
}
