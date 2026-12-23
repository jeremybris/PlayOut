//! Installing store games from their page, and the DLC choice of a Steam game (screens/steam_dlc). The port of
//! state/steamDlc.ts.
//!
//! Importing the module subscribed to 'steam-dlc:applied': [`init`].

use std::cell::Cell;
use std::collections::HashMap;

use playout_shared::translate_vars;
use playout_shared::types::{
    Game, PlayOutEvent, PlayOutEventName, SourceId, SteamDlcAppliedPayload, SteamDlcInfo,
    SteamDlcItem,
};

use super::install_queue::queued_toast_text;
use super::installs::INSTALLS_STORE;
use super::ui::{show_event_toast, EventToast, SteamDlcMode, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{t, tv};
use crate::lib::format::format_bytes;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::platforms::store_name_of;
use crate::window_local::WindowLocal;

const LOG: Log = create_log("steam-dlc");

/// Install a store game through its client, with the toasts the game page has always shown: refused (the reason),
/// queued behind another download, or started. Answers true when the install started or was queued.
pub async fn start_store_install(game: &Game) -> bool {
    if game.installed || game.remote.is_some() {
        return false;
    }
    let Some(store_name) = store_name_of(game.source).filter(|name| !name.is_empty()) else {
        return false;
    };
    let title = display_title(game);
    let failed = || {
        tv(
            "state.steamDlc.installFailed",
            translate_vars! { "title" => &title },
        )
    };
    INSTALLS_STORE.remove(&game.id);
    match api().install_game(&game.id).await {
        Ok(result) if !result.ok => {
            LOG.warn(format_args!(
                "install of {} refused: {}",
                game.id,
                result.error.as_deref().unwrap_or_default()
            ));
            let text = result.error.unwrap_or_else(failed);
            UI_STORE.toast(&text, Some(ToastKind::Error), None);
            false
        }
        Ok(result) => {
            let text = if result.queued.is_some_and(|place| place != 0) {
                queued_toast_text(&title, &game.id)
            } else {
                tv(
                    "state.steamDlc.installing",
                    translate_vars! { "title" => &title, "store" => store_name },
                )
            };
            UI_STORE.toast(&text, None, None);
            true
        }
        Err(err) => {
            LOG.error(format_args!("installGame failed: {err}"));
            UI_STORE.toast(&failed(), Some(ToastKind::Error), None);
            false
        }
    }
}

/// Install a Steam game and turn off `disabled` once the install finishes (Steam installs every owned DLC; the core
/// applies the choice afterwards and reports it through 'steam-dlc:applied'). The choice is always sent once the
/// install started, even with every DLC on: that replaces a choice saved for an earlier install of the game that was
/// stopped.
pub async fn install_steam_game(game: &Game, disabled: &[i64]) {
    if !start_store_install(game).await {
        return;
    }
    let failed = || {
        tv(
            "state.steamDlc.saveFailed",
            translate_vars! { "title" => display_title(game) },
        )
    };
    let text = match api().set_steam_dlc(&game.id, disabled).await {
        Ok(result) if result.ok => return,
        Ok(result) => result.error.unwrap_or_else(failed),
        Err(err) => {
            LOG.error(format_args!("setSteamDlc failed: {err}"));
            failed()
        }
    };
    UI_STORE.toast(&text, Some(ToastKind::Error), None);
}

/// A Steam game's DLC list can be changed here: a local, installed Steam copy (Manage DLC).
pub fn can_manage_steam_dlc(game: Option<&Game>) -> bool {
    game.is_some_and(|game| {
        game.source == SourceId::Steam && game.installed && game.remote.is_none()
    })
}

/// The install picker replaces a plain install: a local Steam game that is not installed.
pub fn picks_steam_dlc(game: Option<&Game>) -> bool {
    game.is_some_and(|game| {
        game.source == SourceId::Steam && !game.installed && game.remote.is_none()
    })
}

/// DLC the picker can turn on or off (Steam-only ones are changed on Steam's own page).
pub fn choosable_dlc(info: Option<&SteamDlcInfo>) -> Vec<SteamDlcItem> {
    info.map_or_else(Vec::new, |info| choosable(info).cloned().collect())
}

fn choosable(info: &SteamDlcInfo) -> impl Iterator<Item = &SteamDlcItem> {
    info.dlc.iter().filter(|dlc| !dlc.steam_only)
}

/// The switches the dialog starts with (app id -> on): at install time the planned choice (else every DLC on), in
/// Manage DLC Steam's current choice.
pub fn initial_choice(info: &SteamDlcInfo, mode: SteamDlcMode) -> HashMap<i64, bool> {
    let installing = mode == SteamDlcMode::Install;
    let planned = info.planned_disabled.as_deref().unwrap_or_default();
    info.dlc
        .iter()
        .map(|dlc| {
            let on = if installing && !dlc.steam_only {
                !planned.contains(&dlc.app_id)
            } else {
                dlc.enabled
            };
            (dlc.app_id, on)
        })
        .collect()
}

/// The DLC to turn off for a choice: every one switched off (Steam-only ones keep what Steam has).
pub fn disabled_from(info: &SteamDlcInfo, choice: &HashMap<i64, bool>) -> Vec<i64> {
    info.dlc
        .iter()
        .filter(|dlc| {
            if dlc.steam_only {
                !dlc.enabled
            } else {
                choice.get(&dlc.app_id) == Some(&false)
            }
        })
        .map(|dlc| dlc.app_id)
        .collect()
}

/// Manage DLC: the choice differs from what Steam has.
pub fn choice_changed(info: &SteamDlcInfo, choice: &HashMap<i64, bool>) -> bool {
    choosable(info).any(|dlc| choice.get(&dlc.app_id).is_some_and(|on| *on != dlc.enabled))
}

/// The line under a DLC's name.
pub fn dlc_description(item: &SteamDlcItem, mode: SteamDlcMode) -> String {
    let mut parts = vec![match item.size_bytes {
        None => t("state.steamDlc.noDownload"),
        Some(bytes) => format_bytes(bytes),
    }];
    if item.steam_only {
        parts.push(t("state.steamDlc.changeInSteam"));
    }
    if mode == SteamDlcMode::Manage {
        if item.pending {
            parts.push(t("state.steamDlc.pending"));
        } else if item.installed {
            parts.push(t("state.steamDlc.installed"));
        }
    }
    parts.join(" · ")
}

/// The core applied the DLC turned off at install time once the install finished (or could not).
pub fn steam_dlc_applied_toast(applied: &SteamDlcAppliedPayload) -> EventToast {
    let title = || translate_vars! { "title" => &applied.title };
    if applied.ok {
        return EventToast {
            text: tv("state.steamDlc.applied", title()),
            kind: Some(ToastKind::Success),
            duration_ms: None,
        };
    }
    EventToast {
        text: applied
            .error
            .clone()
            .unwrap_or_else(|| tv("state.steamDlc.applyFailed", title())),
        kind: Some(ToastKind::Error),
        duration_ms: Some(8000),
    }
}

/// What importing the module did: every 'steam-dlc:applied' is toasted. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::SteamDlcApplied, |event| {
        let PlayOutEvent::SteamDlcApplied(applied) = event else {
            return;
        };
        show_event_toast(Some(steam_dlc_applied_toast(applied)));
    });
}
