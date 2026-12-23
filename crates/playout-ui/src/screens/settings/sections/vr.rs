//! Settings › VR: the port of sections/Vr.tsx.

use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::ApiError;
use playout_shared::translate_vars;
use playout_shared::vr_mods::{
    InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModProgress, VrModProgressPhase,
    VrModsView,
};

use super::alive::use_alive;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::use_t;
use crate::icons::{
    ArrowBigUp, Compass, Download, FolderOpen, Glasses, HardDrive, RefreshCw, RotateCcw, Trash2,
    TriangleAlert,
};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::locale_compare;
use crate::react::*;
use crate::rt;
use crate::screens::settings::common::{fk, short_path, LOG};
use crate::screens::vr_mods::vr_view::{progress_worth_showing, vr_lead, vr_progress_text};
use crate::state::ui::{Modal, SettingsSection, ToastKind, UI_STORE};
use crate::state::vr_mods::{clear_vr_mod_progress, use_vr_mods_store, vr_mod_busy};

const SECTION: SettingsSection = SettingsSection::Vr;

/// A call failed: logged, and toasted with the error's own message, or `fallback` when it has none.
fn fail(what: &str, fallback: &str, err: &ApiError) {
    LOG.error(format_args!("{what} failed: {err}"));
    let message = ipc_error_message(err);
    let text = if message.is_empty() {
        fallback
    } else {
        &message
    };
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// Open a mod's folder, or the VR Mods folder (`None`).
fn open_folder(mod_id: Option<String>, failed: String) {
    rt::spawn_detached(async move {
        if let Err(err) = api().open_vr_mod_folder(mod_id.as_deref()).await {
            fail("openVrModFolder", &failed, &err);
        }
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

/// Settings › VR: VR mods for flat PC games (playout_core::vr_mods), from the Flat2VR release list. Browse VR mods (the
/// browser), where downloads go (the VR Mods folder beside Recompilations), Check for updates, and one card per
/// downloaded mod (Update, Open folder, Remove). Downloads are only kept: PlayOut never runs them.
#[component]
pub fn VrSection() -> Element {
    let t = use_t();
    let version = use_vr_mods_store(|s| s.version);
    let progress = use_vr_mods_store(|s| s.progress.clone());
    let view = use_signal(|| None::<VrModsView>);
    let failed = use_signal(|| false);
    let mut checking = use_signal(|| false);
    let alive = use_alive();

    let load = use_callback({
        let alive = alive.clone();
        move |_: ()| {
            let alive = alive.clone();
            rt::spawn_detached(async move {
                match api().get_vr_mods().await {
                    Ok(next) => {
                        alive.set(view, Some(next));
                        alive.set(failed, false);
                    }
                    Err(err) => {
                        LOG.error(format_args!("getVrMods failed: {err}"));
                        alive.set(failed, true);
                    }
                }
            });
        }
    });
    use_effect_with(version, move |_version| load.call(()));

    let check_updates = {
        let (t, alive) = (t.clone(), alive.clone());
        move |_: ()| {
            if checking() {
                return;
            }
            checking.set(true);
            let (t, alive) = (t.clone(), alive.clone());
            rt::spawn_detached(async move {
                match api().check_vr_mod_updates().await {
                    Ok(updates) => {
                        let text = if updates.is_empty() {
                            t.t("settingsVr.upToDate")
                        } else {
                            t.tv(
                                "settingsVr.downloaded.updatesAvailable",
                                translate_vars! { "count" => updates.len() },
                            )
                        };
                        UI_STORE.toast(&text, Some(ToastKind::Info), None);
                        if alive.get() {
                            load.call(());
                        }
                    }
                    Err(err) => fail("checkVrModUpdates", &t.t("settingsVr.checkFailed"), &err),
                }
                alive.set(checking, false);
            });
        }
    };

    let is_checking = checking();
    let view = view.read();
    let view = view.as_ref();
    let mods: &[VrModEntry] = view.map(|view| view.mods.as_slice()).unwrap_or_default();
    let by_id: HashMap<&str, &VrModEntry> = mods.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut rows: Vec<(&InstalledVrMod, Option<&VrModEntry>)> = view
        .into_iter()
        .flat_map(|view| view.installed.values())
        .map(|rec| (rec, by_id.get(rec.id.as_str()).copied()))
        .collect();
    rows.sort_by(|(a, _), (b, _)| locale_compare(&a.title, &b.title));
    let github = mods.iter().filter(|m| m.github.is_some()).count();

    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsVr.title")} }
                p { class: "settings-section__lead",
                    {match view {
                        Some(view) => vr_lead(mods.len(), github, view.updated.as_deref()),
                        None => t.t("settingsVr.lead"),
                    }}
                }
            }
        }

        if let Some(view) = view {
            div { class: "section",
                div { class: "section__title", {t.t("settingsVr.mods.title")} }
                p { class: "settings-note", {t.t("settingsVr.mods.note")} }
                div { class: "settings-row",
                    span { class: "control__icon", Compass {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label", {t.t("settingsVr.mods.browser")} }
                        span { class: "settings-row__desc",
                            {t.tv(
                                "settingsVr.mods.browseCount",
                                translate_vars! { "count" => mods.len(), "github" => github },
                            )}
                        }
                    }
                    div { class: "settings-row__actions",
                        Button {
                            focus_key: fk(SECTION, "browse"),
                            variant: ButtonVariant::Primary,
                            icon: rsx! { Compass {} },
                            on_press: move |_: ()| {
                                UI_STORE.open_modal(Modal::VrBrowser);
                            },
                            {t.t("settingsVr.mods.browse")}
                        }
                    }
                }
                div { class: "settings-row",
                    span { class: "control__icon", HardDrive {} }
                    div { class: "settings-row__text",
                        span { class: "settings-row__label", {t.t("settingsVr.mods.downloadedTo")} }
                        span { class: "settings-row__value", title: "{view.root}",
                            {short_path(&view.root, None)}
                        }
                    }
                    div { class: "settings-row__actions",
                        Button {
                            focus_key: fk(SECTION, "root"),
                            icon: rsx! { FolderOpen {} },
                            on_press: {
                                let failed = t.t("settingsVr.openFolderFailed");
                                move |_: ()| open_folder(None, failed.clone())
                            },
                            {t.t("settingsVr.mods.open")}
                        }
                    }
                }
            }

            div { class: "section",
                div { class: "section__title", {t.t("settingsVr.downloaded.title")} }
                if !rows.is_empty() {
                    div { class: "settings-row",
                        span { class: "control__icon", Download {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label",
                                {if view.updates.is_empty() {
                                    t.t("settingsVr.downloaded.updates")
                                } else {
                                    t.tv(
                                        "settingsVr.downloaded.updatesAvailable",
                                        translate_vars! { "count" => view.updates.len() },
                                    )
                                }}
                            }
                            span { class: "settings-row__desc",
                                {t.t("settingsVr.downloaded.updatesNote")}
                            }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: fk(SECTION, "check"),
                                icon: busy_icon(is_checking, rsx! { RefreshCw {} }),
                                on_press: check_updates,
                                aria_disabled: is_checking,
                                {t.t("settingsVr.downloaded.check")}
                            }
                        }
                    }
                } else {
                    p { class: "settings-note", {t.t("settingsVr.downloaded.none")} }
                }
                for (rec, entry) in rows.iter() {
                    VrModCard {
                        key: "{rec.id}",
                        rec: InstalledVrMod::clone(rec),
                        entry: entry.cloned(),
                        update: view.updates.get(&rec.id).cloned(),
                        progress: progress.get(&rec.id).cloned(),
                    }
                }
            }
        } else if failed() {
            p { class: "settings-note settings-note--missing", role: "status",
                {t.t("settingsVr.readFailed")}
                " "
                Button {
                    focus_key: fk(SECTION, "retry"),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { RotateCcw {} },
                    on_press: load,
                    {t.t("settingsVr.tryAgain")}
                }
            }
        } else {
            Spinner { label: t.t("settingsVr.reading"), class: "settings-spinner" }
        }
    }
}

/// One downloaded mod: its version, size and progress; Update, Open folder, Remove. `entry`: its entry in the list
/// (None once the list dropped it).
///
/// PORT-NOTE: the original got `fail` and `onRemove` from the section; `fail` is a function here, and the card asks
/// before removing its mod itself.
#[component]
fn VrModCard(
    rec: InstalledVrMod,
    entry: Option<VrModEntry>,
    update: Option<String>,
    progress: Option<VrModProgress>,
) -> Element {
    let t = use_t();
    let key = |name: &str| fk(SECTION, &format!("{}:{name}", rec.id));
    let busy = vr_mod_busy(progress.as_ref());
    let update = update.filter(|version| !version.is_empty());
    let mut detail = vec![rec.tag.clone(), rec.asset.clone()];
    if let Some(bytes) = rec.disk_bytes {
        detail.push(t.tv(
            "settingsVr.card.onDisk",
            translate_vars! { "size" => format_bytes(bytes) },
        ));
    }
    if rec.verified == InstalledVrModVerified::Unverified {
        detail.push(t.t("settingsVr.card.notVerified"));
    }
    detail.retain(|part| !part.is_empty());
    let detail = detail.join(" · ");
    let accent = entry
        .and_then(|entry| entry.accent)
        .filter(|accent| !accent.is_empty());
    let removing = progress
        .as_ref()
        .is_some_and(|progress| progress.phase == VrModProgressPhase::Removing);
    let shown_progress = progress
        .as_ref()
        .filter(|progress| progress_worth_showing(Some(progress), busy));
    let update_text = if removing && busy {
        t.t("settingsVr.card.removing")
    } else if busy {
        t.t("settingsVr.card.downloading")
    } else {
        t.tv(
            "settingsVr.card.updateTo",
            translate_vars! { "version" => update.clone().unwrap_or_default() },
        )
    };

    let on_update = {
        let id = rec.id.clone();
        let failed = t.tv(
            "settingsVr.card.updateFailed",
            translate_vars! { "title" => &rec.title },
        );
        move |_: ()| {
            if busy {
                return;
            }
            let (id, failed) = (id.clone(), failed.clone());
            rt::spawn_detached(async move {
                if let Err(err) = api().update_vr_mod(&id).await {
                    fail("updateVrMod", &failed, &err);
                }
            });
        }
    };
    let on_remove = {
        let (id, title, t) = (rec.id.clone(), rec.title.clone(), t.clone());
        move |_: ()| {
            if busy {
                return;
            }
            let (id, title, confirm_t) = (id.clone(), title.clone(), t.clone());
            UI_STORE.open_modal(Modal::Confirm {
                title: t.tv(
                    "settingsVr.remove.title",
                    translate_vars! { "title" => &title },
                ),
                message: t.t("settingsVr.remove.message"),
                confirm_label: Some(t.t("settingsVr.remove.confirm")),
                cancel_label: None,
                danger: Some(true),
                option: None,
                on_confirm: Rc::new(move |_checked| {
                    let (id, title, t) = (id.clone(), title.clone(), confirm_t.clone());
                    rt::spawn_detached(async move {
                        match api().remove_vr_mod(&id).await {
                            Ok(()) => {
                                clear_vr_mod_progress(&id);
                                UI_STORE.toast(
                                    &t.tv(
                                        "settingsVr.remove.done",
                                        translate_vars! { "title" => &title },
                                    ),
                                    Some(ToastKind::Success),
                                    None,
                                );
                            }
                            Err(err) => fail(
                                "removeVrMod",
                                &t.tv(
                                    "settingsVr.remove.failed",
                                    translate_vars! { "title" => &title },
                                ),
                                &err,
                            ),
                        }
                    });
                }),
            });
        }
    };

    rsx! {
        div { class: "settings-card settings-recomp-card",
            div { class: "settings-row",
                span { class: "control__icon", color: accent, Glasses {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label",
                        "{rec.title}"
                        if let Some(version) = update.as_ref().filter(|_| !busy) {
                            Chip { accent: true, class: "settings-row__chip",
                                {t.tv(
                                    "settingsVr.card.available",
                                    translate_vars! { "version" => version },
                                )}
                            }
                        }
                    }
                    span { class: "settings-row__value", title: "{rec.dir}", "{detail}" }
                    if let Some(progress) = shown_progress {
                        span {
                            class: cx!(
                                "settings-row__desc",
                                (progress.phase == VrModProgressPhase::Failed)
                                    .then_some("settings-recomp-card__error")
                            ),
                            aria_live: "polite",
                            {vr_progress_text(progress)}
                        }
                        if busy {
                            span {
                                class: cx!(
                                    "update-progress",
                                    (progress.phase != VrModProgressPhase::Downloading)
                                        .then_some("update-progress--indeterminate")
                                ),
                                style: format!("--p: {};", js_round(progress.progress.unwrap_or(0.0) * 100.0)),
                            }
                        }
                        if let Some(warning) = progress.warning.as_ref().filter(|text| !text.is_empty()) {
                            span { class: "settings-row__desc settings-recomp-card__warning",
                                TriangleAlert { aria_hidden: "true" }
                                "{warning}"
                            }
                        }
                    }
                }
                div { class: "settings-row__actions",
                    if update.is_some() || busy {
                        Button {
                            focus_key: key("update"),
                            variant: ButtonVariant::Primary,
                            icon: busy_icon(busy, rsx! { ArrowBigUp {} }),
                            on_press: on_update,
                            aria_disabled: busy,
                            "{update_text}"
                        }
                    }
                    Button {
                        focus_key: key("folder"),
                        icon: rsx! { FolderOpen {} },
                        on_press: {
                            let id = rec.id.clone();
                            let failed = t.t("settingsVr.openFolderFailed");
                            move |_: ()| open_folder(Some(id.clone()), failed.clone())
                        },
                        {t.t("settingsVr.card.openFolder")}
                    }
                    Button {
                        focus_key: key("remove"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { Trash2 {} },
                        on_press: on_remove,
                        aria_disabled: busy,
                        {t.t("settingsVr.card.remove")}
                    }
                }
            }
        }
    }
}
