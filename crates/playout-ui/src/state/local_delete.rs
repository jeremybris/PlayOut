//! "Delete from this PC": when it is offered, what its prompt says and the delete itself. The port of
//! state/localDelete.ts.

use std::rc::Rc;

use playout_shared::translate_vars;
use playout_shared::types::{
    Game, LocalDeleteOptions, LocalDeletePlan, LocalDeletePlanKind, LocalDeletePlanOpens,
    RemoteGameInfo,
};

use super::library::LIBRARY_STORE;
use super::streaming::STREAMING_STORE;
use super::ui::{ConfirmOption, Modal, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::i18n::{t, tv};
use crate::lib::format::format_bytes;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::rt;

const LOG: Log = create_log("local-delete");

/// What [`can_delete_locally`] needs to know of the moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalDeleteState {
    /// The game running now.
    pub running_id: Option<String>,
    /// The game is in the install queue.
    pub queued: bool,
}

/// "Delete from this PC" (PlayMenu and the cover menu): offered for an installed game of this PC only, never for a
/// host's game, while it runs, or while it is in the install queue. The core checks all of it again (its local delete
/// service).
pub fn can_delete_locally(game: Option<&Game>, state: LocalDeleteState) -> bool {
    let Some(game) = game else {
        return false;
    };
    if !game.installed || game.remote.is_some() || game.id.starts_with("remote:") {
        return false;
    }
    if state.running_id.as_deref() == Some(game.id.as_str()) {
        return false;
    }
    !state.queued
}

/// At most six paths, then "… and N more" (the sizes, " (12 GB)", are numbers and units: no words to translate).
fn path_list(paths: &[String]) -> String {
    let mut lines: Vec<String> = paths.iter().take(6).cloned().collect();
    if paths.len() > 6 {
        lines.push(tv(
            "state.localDelete.more",
            translate_vars! { "count" => (paths.len() - 6) as i64 },
        ));
    }
    lines.join("\n")
}

/// " (12 GB)", or nothing when the size is not known.
fn size_text(bytes: Option<i64>) -> String {
    bytes.map_or_else(String::new, |bytes| format!(" ({})", format_bytes(bytes)))
}

/// A name that is there (`Some` and not empty), as the original's truthiness checks read it.
fn filled(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.is_empty())
}

/// The confirm text of a plan: exactly what happens, and what does not (other PCs, saves, the store account).
pub fn local_delete_message(
    plan: &LocalDeletePlan,
    title: &str,
    hosts: &[RemoteGameInfo],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    match plan.kind {
        LocalDeletePlanKind::Files => {
            let size = size_text(plan.total_bytes);
            let what = if let [path] = plan.paths.as_slice() {
                format!("{path}{size}")
            } else {
                let files = tv(
                    "state.localDelete.files",
                    translate_vars! { "count" => plan.paths.len() as i64, "size" => size },
                );
                format!("{files}\n{}", path_list(&plan.paths))
            };
            let to_recycle_bin = tv(
                "state.localDelete.toRecycleBin",
                translate_vars! { "title" => title },
            );
            lines.push(format!("{to_recycle_bin}\n{what}"));
            if let Some(kept) = plan.kept.as_ref().filter(|kept| !kept.is_empty()) {
                lines.push(tv(
                    "state.localDelete.kept",
                    translate_vars! { "count" => kept.len() as i64, "files" => kept.join(", ") },
                ));
            }
            if let Some(u) = plan.updates_dlc.as_ref().filter(|u| !u.paths.is_empty()) {
                let updates = tv(
                    "state.localDelete.updatesDlc",
                    translate_vars! { "size" => size_text(u.total_bytes) },
                );
                lines.push(format!("{updates}\n{}", path_list(&u.paths)));
            }
        }
        LocalDeletePlanKind::Store if plan.opens == Some(LocalDeletePlanOpens::Settings) => {
            lines.push(tv(
                "state.localDelete.windowsSettings",
                translate_vars! { "title" => title },
            ));
        }
        LocalDeletePlanKind::Store => lines.push(match filled(plan.store_name.as_deref()) {
            Some(store) => tv(
                "state.localDelete.store",
                translate_vars! { "title" => title, "store" => store },
            ),
            None => tv(
                "state.localDelete.storeUnnamed",
                translate_vars! { "title" => title },
            ),
        }),
        LocalDeletePlanKind::Uninstaller => lines.push(tv(
            "state.localDelete.uninstaller",
            translate_vars! {
                "title" => title,
                "path" => plan.paths.first().map_or("", String::as_str),
            },
        )),
        LocalDeletePlanKind::RemoveOnly | LocalDeletePlanKind::Refused => {}
    }
    lines.push(t(match plan.kind {
        LocalDeletePlanKind::Store => "state.localDelete.onlyThisPcStore",
        LocalDeletePlanKind::Files if plan.folder == Some(true) => "state.localDelete.folder",
        // ROM files only: the Emulation folder's saves, states and memory cards are never in the plan.
        LocalDeletePlanKind::Files => "state.localDelete.onlyThisPcFiles",
        _ => "state.localDelete.onlyThisPcUninstaller",
    }));
    let names = |list: &[&RemoteGameInfo]| -> String {
        let names: Vec<&str> = list.iter().map(|h| h.host_name.as_str()).collect();
        names.join(", ")
    };
    // A host's copy shows as Download here only when it can be downloaded (a ROM); otherwise it can still be streamed.
    let download: Vec<&RemoteGameInfo> = hosts.iter().filter(|h| h.downloadable).collect();
    let stream: Vec<&RemoteGameInfo> = hosts
        .iter()
        .filter(|h| !h.downloadable && h.streamable)
        .collect();
    if !download.is_empty() {
        lines.push(tv(
            "state.localDelete.hostKeeps",
            translate_vars! { "count" => download.len() as i64, "hosts" => names(&download) },
        ));
    }
    if !stream.is_empty() {
        lines.push(tv(
            "state.localDelete.hostStreams",
            translate_vars! { "hosts" => names(&stream) },
        ));
    }
    lines.join("\n\n")
}

/// Remove only the library record (the existing "Remove from library"), for a game whose files cannot go safely.
fn confirm_remove_only(game: &Game, reason: &str, on_removed: Option<Rc<dyn Fn()>>) {
    let title = display_title(game);
    let game_id = game.id.clone();
    UI_STORE.open_modal(Modal::Confirm {
        title: t("state.localDelete.removeOnly.title"),
        message: tv(
            "state.localDelete.removeOnly.message",
            translate_vars! { "title" => &title, "reason" => reason },
        ),
        confirm_label: Some(t("state.localDelete.removeOnly.confirm")),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_| {
            let game_id = game_id.clone();
            let title = title.clone();
            let on_removed = on_removed.clone();
            rt::spawn_detached(async move {
                match api().remove_game(&game_id).await {
                    Ok(()) => {
                        LIBRARY_STORE.remove_game(&game_id);
                        UI_STORE.toast(
                            &tv(
                                "state.localDelete.removeOnly.done",
                                translate_vars! { "title" => &title },
                            ),
                            None,
                            None,
                        );
                        if let Some(on_removed) = on_removed {
                            on_removed();
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("removeGame failed: {err}"));
                        UI_STORE.toast(
                            &t("state.localDelete.removeOnly.failed"),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            });
        }),
    });
}

/// Ask the core what deleting the game would do, show it in a confirm dialog and run it on confirm. `on_removed` runs
/// once the record left the library (ROM files, a manual game's folder or uninstaller): the detail panel closes there.
pub async fn start_local_delete(game: &Game, on_removed: Option<Rc<dyn Fn()>>) {
    let title = display_title(game);
    let plan = match api().get_local_delete_plan(&game.id).await {
        Ok(plan) => plan,
        Err(err) => {
            LOG.error(format_args!("getLocalDeletePlan failed: {err}"));
            UI_STORE.toast(
                &tv(
                    "state.localDelete.checkFailed",
                    translate_vars! { "title" => &title },
                ),
                Some(ToastKind::Error),
                None,
            );
            return;
        }
    };
    if plan.kind == LocalDeletePlanKind::Refused {
        let reason = plan.reason.clone().unwrap_or_else(|| {
            tv(
                "state.localDelete.refused",
                translate_vars! { "title" => &title },
            )
        });
        UI_STORE.toast(&reason, Some(ToastKind::Error), None);
        return;
    }
    if plan.kind == LocalDeletePlanKind::RemoveOnly {
        let reason = plan
            .reason
            .clone()
            .unwrap_or_else(|| t("state.localDelete.notSafe"));
        confirm_remove_only(game, &reason, on_removed);
        return;
    }
    let hosts = STREAMING_STORE
        .get_state()
        .remote
        .as_ref()
        .and_then(|remote| remote.also_on_host.get(&game.id).cloned())
        .unwrap_or_default();
    let has_updates_dlc = plan
        .updates_dlc
        .as_ref()
        .is_some_and(|u| !u.paths.is_empty());
    let confirm_label = match plan.kind {
        LocalDeletePlanKind::Store if plan.opens == Some(LocalDeletePlanOpens::Settings) => {
            t("state.localDelete.confirm.windowsSettings")
        }
        LocalDeletePlanKind::Store => match filled(plan.store_name.as_deref()) {
            Some(store) => tv(
                "state.localDelete.confirm.store",
                translate_vars! { "store" => store },
            ),
            None => t("state.localDelete.confirm.storeUnnamed"),
        },
        LocalDeletePlanKind::Uninstaller => t("state.localDelete.confirm.uninstaller"),
        _ => t("state.localDelete.confirm.delete"),
    };
    let game_id = game.id.clone();
    UI_STORE.open_modal(Modal::Confirm {
        title: t("state.localDelete.title"),
        message: local_delete_message(&plan, &title, &hosts),
        confirm_label: Some(confirm_label),
        cancel_label: None,
        danger: Some(true),
        // The game's updates and DLC (PS3 / Switch / Xbox 360): listed above, deleted with it unless this is turned
        // off.
        option: has_updates_dlc.then(|| ConfirmOption {
            label: t("state.localDelete.updatesOption.label"),
            description: Some(t("state.localDelete.updatesOption.description")),
            checked: true,
        }),
        on_confirm: Rc::new(move |with_updates_dlc| {
            let game_id = game_id.clone();
            let title = title.clone();
            let on_removed = on_removed.clone();
            rt::spawn_detached(async move {
                let options = LocalDeleteOptions {
                    updates_dlc: Some(has_updates_dlc && with_updates_dlc),
                };
                match api().delete_game_locally(&game_id, Some(options)).await {
                    Ok(result) => {
                        if !result.ok {
                            UI_STORE.toast(&result.message, Some(ToastKind::Error), None);
                            return;
                        }
                        UI_STORE.toast(&result.message, Some(ToastKind::Success), None);
                        if result.removed == Some(true) {
                            LIBRARY_STORE.remove_game(&game_id);
                            if let Some(on_removed) = on_removed {
                                on_removed();
                            }
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("deleteGameLocally failed: {err}"));
                        UI_STORE.toast(
                            &tv(
                                "state.localDelete.failed",
                                translate_vars! { "title" => &title },
                            ),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            });
        }),
    });
}
