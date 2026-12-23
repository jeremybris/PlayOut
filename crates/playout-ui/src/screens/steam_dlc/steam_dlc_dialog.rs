//! The DLC picker of a Steam game (before an install) and Manage DLC (an installed game): the port of
//! SteamDlcDialog.tsx.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::SteamDlcInfo;

use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::i18n::use_t;
use crate::icons::ExternalLink;
use crate::input::focus::set_focus;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::react::{use_effect_with, use_latest, use_unmount};
use crate::rt;
use crate::state::library::{use_game, LIBRARY_STORE};
use crate::state::steam_dlc::{
    choice_changed, choosable_dlc, disabled_from, dlc_description, initial_choice,
    install_steam_game,
};
use crate::state::ui::{SteamDlcMode, ToastKind, UI_STORE};
use crate::store::Shared;

const LOG: Log = create_log("steam-dlc");

const KEY: &str = "steam-dlc";
const KEY_ALL_ON: &str = "steam-dlc:all-on";
const KEY_ALL_OFF: &str = "steam-dlc:all-off";
const KEY_PRIMARY: &str = "steam-dlc:primary";
const KEY_CANCEL: &str = "steam-dlc:cancel";
const KEY_STEAM: &str = "steam-dlc:steam";
const KEY_RETRY: &str = "steam-dlc:retry";

/// `KEYS.dlc(appId)`.
fn dlc_key(app_id: i64) -> String {
    format!("{KEY}:dlc:{app_id}")
}

/// All on / All off show from this many DLC that can be switched.
pub const QUICK_ACTIONS_FROM: usize = 4;

/// The list as read: `n` is the load it answers (the dialog's `load` counter), so a reload shows its spinner.
struct Loaded {
    n: u32,
    info: Option<SteamDlcInfo>,
    /// `api.steamDlc` failed outright (the call, not the list: that is `info.error`).
    failed: Option<String>,
}

/// `true` while the dialog is mounted: a detached task asks it before it touches the dialog's signals (React ignored
/// a `setState` after the unmount).
fn use_alive() -> Rc<Cell<bool>> {
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let alive = alive.clone();
        move || alive.set(false)
    });
    alive
}

/// A Steam game's DLC with a switch each (the core's steam_dlc). Install: chosen before the install; Steam installs
/// the game with every owned DLC and, once it finishes, PlayOut closes and reopens Steam once to remove the DLC turned
/// off. A game without DLC to choose installs straight away (the dialog only shows its spinner). Manage: the installed
/// game's DLC as Steam has them; Apply closes and reopens Steam (never during a game; the core says why it cannot).
/// Steam's own page ("Open in Steam") is always offered, and is the only way for opt-in / game-managed DLC.
#[component]
pub fn SteamDlcDialog(game_id: String, mode: SteamDlcMode, on_close: EventHandler<()>) -> Element {
    let game = use_game(Some(&game_id));
    let t = use_t();
    let title = match &game {
        Some(game) => display_title(game),
        None => t.t("steamDlc.thisGame"),
    };
    let installing = mode == SteamDlcMode::Install;

    let mut load = use_signal(|| 0_u32);
    let mut loaded = use_signal(|| None::<Shared<Loaded>>);
    let mut busy = use_signal(|| false);
    let mut apply_error = use_signal(|| None::<String>);
    // The switches (appId -> on). They follow each list read.
    // PORT-NOTE: the original reset them during the render that first saw a new list. A signal must not be written
    // during a render, so the load below sets them together with the list; both reach the same render.
    let mut choice = use_signal(HashMap::<i64, bool>::new);
    let alive = use_alive();
    let latest_close = use_latest(on_close);

    // Only a new load re-reads (on_close is the host's stable close for this modal).
    use_effect_with((game_id.clone(), mode, load()), {
        let t = t.clone();
        move |(game_id, mode, n)| {
            let (game_id, mode, n) = (game_id.clone(), *mode, *n);
            // Cancelled by the cleanup: the `cancelled` flag of the original.
            let task = rt::spawn_detached(async move {
                let next = match api().steam_dlc(&game_id).await {
                    Ok(info) => {
                        let failed = info.error.as_ref().is_some_and(|error| !error.is_empty());
                        // Install: nothing to choose (no DLC, or only Steam-only ones) installs straight away.
                        if mode == SteamDlcMode::Install
                            && !failed
                            && choosable_dlc(Some(&info)).is_empty()
                        {
                            let current = LIBRARY_STORE.with(|s| s.by_id.get(&game_id).cloned());
                            if let Some(current) = current {
                                rt::spawn_detached(async move {
                                    install_steam_game(&current, &[]).await;
                                });
                            }
                            let on_close = latest_close.cloned();
                            on_close.call(());
                            return;
                        }
                        Loaded {
                            n,
                            info: Some(info),
                            failed: None,
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("steamDlc failed: {err}"));
                        Loaded {
                            n,
                            info: None,
                            failed: Some(t.t("steamDlc.readFailed")),
                        }
                    }
                };
                choice.set(
                    next.info
                        .as_ref()
                        .map(|info| initial_choice(info, mode))
                        .unwrap_or_default(),
                );
                loaded.set(Some(Shared::new(next)));
            });
            move || task.cancel()
        }
    });

    // A re-read after Apply keeps the list on screen (Apply waits for it); Try again after an error shows the spinner.
    let current = loaded();
    let refreshing = current.as_ref().is_some_and(|loaded| loaded.n != load());
    let last_error = current
        .as_ref()
        .and_then(|loaded| {
            loaded
                .failed
                .clone()
                .or_else(|| loaded.info.as_ref().and_then(|info| info.error.clone()))
        })
        .filter(|error| !error.is_empty());
    let loading = current.is_none() || (refreshing && last_error.is_some());
    let info = current.as_ref().and_then(|loaded| loaded.info.clone());
    let error = if loading { None } else { last_error };
    let on = choice();

    let switchable: Vec<i64> = choosable_dlc(info.as_ref())
        .iter()
        .map(|dlc| dlc.app_id)
        .collect();
    let quick_actions = switchable.len() >= QUICK_ACTIONS_FROM;
    let ready = !loading && error.is_none() && info.is_some();
    let first_key = if quick_actions {
        Some(KEY_ALL_ON.to_string())
    } else {
        switchable.first().map(|app_id| dlc_key(*app_id))
    };
    // Focus the list once it shows (the footer had it while loading): only when the list (re)appears.
    use_effect_with((ready, current.clone()), move |(ready, _)| {
        if let (true, Some(first_key)) = (*ready, &first_key) {
            set_focus(first_key);
        }
    });

    let mut set_one = move |app_id: i64, value: bool| {
        apply_error.set(None);
        choice.write().insert(app_id, value);
    };
    let set_all = use_callback(move |value: bool| {
        apply_error.set(None);
        let mut on = choice.write();
        for app_id in &switchable {
            on.insert(*app_id, value);
        }
    });

    let open_in_steam = {
        let t = t.clone();
        let game_id = game_id.clone();
        move |_: ()| {
            let t = t.clone();
            let game_id = game_id.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_steam_dlc_page(&game_id).await {
                    LOG.error(format_args!("openSteamDlcPage failed: {err}"));
                    UI_STORE.toast(
                        &t.t("steamDlc.openSteamFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    };

    let install = use_callback(move |disabled: Vec<i64>| {
        on_close.call(());
        if let Some(game) = game.clone() {
            rt::spawn_detached(async move {
                install_steam_game(&game, &disabled).await;
            });
        }
    });
    let install_chosen = {
        let info = info.clone();
        move |_: ()| {
            if let Some(info) = &info {
                let disabled = disabled_from(info, &choice.peek());
                install.call(disabled);
            }
        }
    };

    let apply = {
        let t = t.clone();
        let title = title.clone();
        let info = info.clone();
        move |_: ()| {
            let Some(info) = &info else { return };
            if *busy.peek() {
                return;
            }
            busy.set(true);
            apply_error.set(None);
            let disabled = disabled_from(info, &choice.peek());
            let t = t.clone();
            let title = title.clone();
            let game_id = game_id.clone();
            let alive = alive.clone();
            // Not cancelled with the dialog: the toast shows even when it was closed meanwhile.
            rt::spawn_detached(async move {
                let failed = match api().set_steam_dlc(&game_id, &disabled).await {
                    Ok(result) if result.ok => {
                        let text = if result.planned == Some(true) {
                            t.tv(
                                "steamDlc.savedForInstall",
                                translate_vars! { "title" => title },
                            )
                        } else {
                            t.t("steamDlc.applying")
                        };
                        UI_STORE.toast(&text, Some(ToastKind::Success), None);
                        None
                    }
                    Ok(result) => Some(
                        result
                            .error
                            .unwrap_or_else(|| t.t("steamDlc.steamApplyFailed")),
                    ),
                    Err(err) => {
                        LOG.error(format_args!("setSteamDlc failed: {err}"));
                        Some(t.t("steamDlc.applyFailed"))
                    }
                };
                if !alive.get() {
                    return;
                }
                match failed {
                    Some(failed) => apply_error.set(Some(failed)),
                    None => load += 1,
                }
                busy.set(false);
            });
        }
    };

    let is_busy = busy();
    let changed =
        ready && !installing && info.as_ref().is_some_and(|info| choice_changed(info, &on));
    // Manage DLC needs Steam's install record of the game (its appmanifest); without one only Steam's page can help.
    let blocked = match &info {
        Some(info) if !installing => info
            .blocked
            .clone()
            .or_else(|| {
                (!info.installed).then(|| {
                    t.tv(
                        "steamDlc.noInstallRecord",
                        translate_vars! { "title" => &title },
                    )
                })
            })
            .filter(|blocked| !blocked.is_empty()),
        _ => None,
    };
    let ownership_unknown = info
        .as_ref()
        .is_some_and(|info| info.dlc.iter().any(|dlc| dlc.owned.is_none()));
    let steam_running = info.as_ref().is_some_and(|info| info.steam_running);

    let footer = rsx! {
        // One place for the button of the error and list footers, so it keeps its focus when one replaces the other.
        if !loading {
            Button {
                focus_key: KEY_STEAM,
                variant: ButtonVariant::Ghost,
                icon: rsx! { ExternalLink {} },
                on_press: open_in_steam,
                {t.t("steamDlc.openInSteam")}
            }
        }
        if loading {
            Button { focus_key: KEY_CANCEL, on_press: on_close, {t.t("steamDlc.cancel")} }
        } else if error.is_some() {
            Button { focus_key: KEY_RETRY, on_press: move |_: ()| load += 1,
                {t.t("steamDlc.tryAgain")}
            }
            if installing {
                Button { focus_key: KEY_CANCEL, on_press: on_close, {t.t("steamDlc.cancel")} }
                Button {
                    focus_key: KEY_PRIMARY,
                    variant: ButtonVariant::Primary,
                    on_press: move |_: ()| install.call(Vec::new()),
                    {t.t("steamDlc.installAnyway")}
                }
            } else {
                Button { focus_key: KEY_CANCEL, on_press: on_close, {t.t("steamDlc.close")} }
            }
        } else if installing {
            Button { focus_key: KEY_CANCEL, on_press: on_close, {t.t("steamDlc.cancel")} }
            Button {
                focus_key: KEY_PRIMARY,
                variant: ButtonVariant::Primary,
                on_press: install_chosen,
                {t.t("steamDlc.install")}
            }
        } else {
            Button { focus_key: KEY_CANCEL, on_press: on_close, {t.t("steamDlc.close")} }
            Button {
                focus_key: KEY_PRIMARY,
                variant: ButtonVariant::Primary,
                disabled: !changed || blocked.is_some() || is_busy || refreshing,
                icon: is_busy.then(|| rsx! { Spinner { size: SpinnerSize::Sm } }),
                on_press: apply,
                if is_busy {
                    {t.t("steamDlc.applyingButton")}
                } else if steam_running {
                    {t.t("steamDlc.applyAndRestart")}
                } else {
                    {t.t("steamDlc.apply")}
                }
            }
        }
    };

    let preferred = error.is_some().then(|| {
        if installing {
            KEY_PRIMARY.to_string()
        } else {
            KEY_RETRY.to_string()
        }
    });
    let heading = t.tv(
        if installing {
            "steamDlc.titleInstall"
        } else {
            "steamDlc.titleManage"
        },
        translate_vars! { "title" => &title },
    );
    let apply_error = apply_error().filter(|error| !error.is_empty());

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            focus_key: KEY.to_string(),
            preferred_child_focus_key: preferred,
            class: "steam-dlc",
            title: heading,
            on_close,
            footer,
            if loading {
                Spinner { label: t.t("steamDlc.reading"), class: "steam-dlc__status" }
            } else if let Some(error) = error {
                p { class: "dialog__message",
                    "{error} "
                    if installing {
                        {t.t("steamDlc.errorInstall")}
                    } else {
                        {t.t("steamDlc.errorManage")}
                    }
                }
            } else if let Some(info) = info {
                p { class: "dialog__message",
                    if installing {
                        {t.t("steamDlc.introInstall")}
                    } else if info.steam_running {
                        {t.t("steamDlc.introManageRestart")}
                    } else {
                        {t.t("steamDlc.introManage")}
                    }
                }
                if ownership_unknown {
                    p { class: "steam-dlc__note", {t.t("steamDlc.ownershipUnknown")} }
                }
                if quick_actions {
                    div { class: "steam-dlc__quick",
                        Button { focus_key: KEY_ALL_ON, on_press: move |_: ()| set_all.call(true),
                            {t.t("steamDlc.allOn")}
                        }
                        Button { focus_key: KEY_ALL_OFF, on_press: move |_: ()| set_all.call(false),
                            {t.t("steamDlc.allOff")}
                        }
                    }
                }
                if info.dlc.is_empty() {
                    p { class: "steam-dlc__note", {t.t("steamDlc.noDlc")} }
                } else {
                    div {
                        class: "steam-dlc__list",
                        role: "group",
                        aria_label: t.t("steamDlc.listLabel"),
                        for (app_id , dlc) in info.dlc.iter().map(|dlc| (dlc.app_id, dlc)) {
                            Toggle {
                                key: "{app_id}",
                                focus_key: dlc_key(app_id),
                                label: dlc.name.clone(),
                                description: dlc_description(dlc, mode),
                                checked: on.get(&app_id).copied().unwrap_or(dlc.enabled),
                                disabled: dlc.steam_only,
                                on_change: move |value: bool| set_one(app_id, value),
                            }
                        }
                    }
                }
                if info.not_owned_count > 0 {
                    p { class: "steam-dlc__note",
                        {t.tv("steamDlc.notOwned", translate_vars! { "count" => info.not_owned_count })}
                    }
                }
                if let Some(blocked) = blocked {
                    p { class: "steam-dlc__note steam-dlc__note--warn", "{blocked}" }
                }
                if let Some(apply_error) = apply_error {
                    p { class: "steam-dlc__note steam-dlc__note--error", role: "alert", "{apply_error}" }
                }
            }
        }
    }
}
