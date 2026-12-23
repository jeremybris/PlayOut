//! The port of localDelete.test.ts.

pub(super) mod api;

use std::cell::Cell;
use std::rc::Rc;

use playout_shared::types::{
    Game, LocalDeleteOptions, LocalDeletePlan, LocalDeletePlanKind, LocalDeletePlanOpens,
    LocalDeletePlanUpdatesDlc, LocalDeleteResult, RemoteGameInfo,
};
use serde_json::json;

use self::api::TestApi;
use super::install_queue_tests::{self, toasts};
use super::library::LIBRARY_STORE;
use super::local_delete::{
    can_delete_locally, local_delete_message, start_local_delete, LocalDeleteState,
};
use super::ui::{ConfirmOption, Modal, UI_STORE};
use crate::testing::{settle, ui_test};

fn game() -> Game {
    install_queue_tests::game("rom:a", "Game A", json!({}))
}

fn plan(game_id: &str, kind: LocalDeletePlanKind, paths: &[&str]) -> LocalDeletePlan {
    LocalDeletePlan {
        game_id: game_id.into(),
        kind,
        reason: None,
        paths: paths.iter().map(|path| path.to_string()).collect(),
        total_bytes: None,
        kept: None,
        store_name: None,
        folder: None,
        opens: None,
        updates_dlc: None,
    }
}

fn den_pc(downloadable: bool, streamable: bool) -> RemoteGameInfo {
    RemoteGameInfo {
        host_name: "Den PC".into(),
        downloadable,
        streamable,
        ..Default::default()
    }
}

fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{part:?} is not in {text:?}");
}

fn assert_lacks(text: &str, part: &str) {
    assert!(!text.contains(part), "{part:?} is in {text:?}");
}

// describe('canDeleteLocally')

#[test]
fn offers_it_only_for_an_installed_game_of_this_pc_that_nothing_runs_or_downloads() {
    let none = LocalDeleteState::default;
    let running = |id: &str| LocalDeleteState {
        running_id: Some(id.into()),
        queued: false,
    };
    let game = game();
    assert!(can_delete_locally(Some(&game), none()));
    let uninstalled = Game {
        installed: false,
        ..game.clone()
    };
    assert!(!can_delete_locally(Some(&uninstalled), none()));
    let of_a_host = Game {
        id: "remote:h:rom:a".into(),
        ..game.clone()
    };
    assert!(!can_delete_locally(Some(&of_a_host), none()));
    let remote = Game {
        remote: Some(RemoteGameInfo::default()),
        ..game.clone()
    };
    assert!(!can_delete_locally(Some(&remote), none()));
    assert!(!can_delete_locally(Some(&game), running("rom:a")));
    assert!(can_delete_locally(Some(&game), running("rom:b")));
    let queued = LocalDeleteState {
        running_id: None,
        queued: true,
    };
    assert!(!can_delete_locally(Some(&game), queued));
    assert!(!can_delete_locally(None, none()));
}

// describe('localDeleteMessage')

#[test]
fn names_the_files_their_size_and_what_stays() {
    ui_test(async {
        let plan = LocalDeletePlan {
            total_bytes: Some(2048),
            kept: Some(vec!["D:\\roms\\psx\\Shared.bin".into()]),
            ..plan(
                "rom:a",
                LocalDeletePlanKind::Files,
                &["D:\\roms\\psx\\A.cue", "D:\\roms\\psx\\A.bin"],
            )
        };
        let text = local_delete_message(&plan, "Game A", &[den_pc(true, true)]);
        assert_contains(&text, "Recycle Bin");
        assert_contains(&text, "D:\\roms\\psx\\A.bin");
        assert_contains(&text, "2 files");
        assert_contains(&text, "Shared.bin");
        assert_contains(&text, "saves are not touched");
        assert_contains(&text, "Den PC keeps its copy; it shows as Download here.");
    });
}

#[test]
fn says_the_store_asks_and_the_account_is_not_affected() {
    ui_test(async {
        let plan = LocalDeletePlan {
            store_name: Some("Steam".into()),
            ..plan("steam:1", LocalDeletePlanKind::Store, &[])
        };
        let text = local_delete_message(&plan, "Portal", &[]);
        assert_contains(&text, "Steam will ask to uninstall Portal");
        assert_contains(&text, "store account");
    });
}

#[test]
fn says_only_windows_settings_opens_for_an_xbox_game() {
    ui_test(async {
        let plan = LocalDeletePlan {
            store_name: Some("Xbox".into()),
            opens: Some(LocalDeletePlanOpens::Settings),
            ..plan("xbox:a", LocalDeletePlanKind::Store, &[])
        };
        let text = local_delete_message(&plan, "Halo", &[]);
        assert_contains(
            &text,
            "Windows Settings opens on Apps: uninstall Halo from Apps there",
        );
        assert_lacks(&text, "will ask to uninstall");
    });
}

#[test]
fn offers_streaming_not_download_here_when_the_host_copy_cannot_be_downloaded() {
    ui_test(async {
        let plan = plan(
            "manual:a",
            LocalDeletePlanKind::Uninstaller,
            &["D:/A/unins000.exe"],
        );
        let text = local_delete_message(&plan, "Game A", &[den_pc(false, true)]);
        assert_contains(&text, "You can still stream it from Den PC.");
        assert_lacks(&text, "Download here");
        assert_contains(&text, "leaves your library once it is uninstalled");
    });
}

#[test]
fn says_a_manual_game_s_folder_goes_whole_saves_included() {
    ui_test(async {
        let plan = LocalDeletePlan {
            folder: Some(true),
            ..plan("manual:a", LocalDeletePlanKind::Files, &["D:/Games/A"])
        };
        let text = local_delete_message(&plan, "Game A", &[]);
        assert_contains(&text, "saves included, goes to the Recycle Bin");
        assert_lacks(&text, "saves are not touched");
    });
}

#[test]
fn lists_the_updates_and_dlc_with_their_size() {
    ui_test(async {
        let update = "E:\\Emulation\\Updates and DLC\\PS3\\dev_hdd0\\game\\BLUS30443";
        let text = local_delete_message(
            &LocalDeletePlan {
                total_bytes: Some(10),
                updates_dlc: Some(LocalDeletePlanUpdatesDlc {
                    paths: vec![update.into(), format!("{update}DATA")],
                    total_bytes: Some(3 * 1024 * 1024 * 1024),
                }),
                ..plan(
                    "rom:a",
                    LocalDeletePlanKind::Files,
                    &["D:\\roms\\ps3\\A.ps3"],
                )
            },
            "Game A",
            &[],
        );
        assert_contains(
            &text,
            &format!("Its updates and DLC (3.0 GB):\n{update}\n{update}DATA"),
        );
        // Unknown size: no size; more than six: the rest counted.
        let nsp = || plan("rom:a", LocalDeletePlanKind::Files, &["D:\\roms\\A.nsp"]);
        let long = local_delete_message(
            &LocalDeletePlan {
                updates_dlc: Some(LocalDeletePlanUpdatesDlc {
                    paths: (0..8).map(|i| format!("E:\\U\\{i}.nsp")).collect(),
                    total_bytes: None,
                }),
                ..nsp()
            },
            "Game A",
            &[],
        );
        assert_contains(&long, "Its updates and DLC:\nE:\\U\\0.nsp");
        assert_contains(&long, "E:\\U\\5.nsp\n… and 2 more");
        assert_lacks(&long, "E:\\U\\6.nsp");
        // None: not mentioned.
        assert_lacks(
            &local_delete_message(&nsp(), "Game A", &[]),
            "updates and DLC",
        );
    });
}

// describe('startLocalDelete')

/// The confirm dialog on top of the stack.
struct Confirm {
    title: String,
    message: String,
    confirm_label: Option<String>,
    danger: Option<bool>,
    option: Option<ConfirmOption>,
    on_confirm: Rc<dyn Fn(bool)>,
}

fn top_confirm() -> Confirm {
    let top = UI_STORE.with(|s| s.modals.last().map(|m| m.modal.clone()));
    let Some(Modal::Confirm {
        title,
        message,
        confirm_label,
        danger,
        option,
        on_confirm,
        ..
    }) = top
    else {
        panic!("a confirm dialog is open");
    };
    Confirm {
        title,
        message,
        confirm_label,
        danger,
        option,
        on_confirm,
    }
}

/// The library holds the game: what the original's spy on `removeGame` saw shows as the game leaving it.
fn library_with_game() {
    LIBRARY_STORE.apply_games(vec![game()]);
}

fn in_library() -> bool {
    LIBRARY_STORE.with(|s| s.by_id.contains_key("rom:a"))
}

/// A callback that notes it ran.
fn on_removed() -> (Rc<Cell<bool>>, Option<Rc<dyn Fn()>>) {
    let ran = Rc::new(Cell::new(false));
    let callback = {
        let ran = ran.clone();
        Rc::new(move || ran.set(true))
    };
    (ran, Some(callback))
}

fn with_updates_dlc(delete: bool) -> (String, Option<LocalDeleteOptions>) {
    (
        "rom:a".into(),
        Some(LocalDeleteOptions {
            updates_dlc: Some(delete),
        }),
    )
}

#[test]
fn shows_main_s_refusal_as_an_error_toast_and_opens_nothing() {
    ui_test(async {
        let api = TestApi::provide();
        api.get_local_delete_plan.resolve_once(LocalDeletePlan {
            reason: Some("Game A is running. Quit it first.".into()),
            ..plan("rom:a", LocalDeletePlanKind::Refused, &[])
        });
        start_local_delete(&game(), None).await;
        assert!(UI_STORE.with(|s| s.modals.is_empty()));
        assert_eq!(toasts(), ["error:Game A is running. Quit it first."]);
    });
}

#[test]
fn deletes_on_confirm_drops_the_record_and_closes_the_panel() {
    ui_test(async {
        let api = TestApi::provide();
        api.get_local_delete_plan.resolve_once(LocalDeletePlan {
            total_bytes: Some(1),
            ..plan("rom:a", LocalDeletePlanKind::Files, &["D:\\roms\\A.iso"])
        });
        api.delete_game_locally.resolve_once(LocalDeleteResult {
            ok: true,
            kind: Some(LocalDeletePlanKind::Files),
            removed: Some(true),
            message: "Moved Game A to the Recycle Bin".into(),
        });
        library_with_game();
        assert!(in_library());
        let (removed, callback) = on_removed();
        start_local_delete(&game(), callback).await;
        let modal = top_confirm();
        assert_eq!(modal.danger, Some(true));
        // No updates and DLC: no switch, and none deleted whatever the dialog passes.
        assert!(modal.option.is_none());
        (modal.on_confirm)(true);
        settle().await;
        assert!(removed.get());
        assert_eq!(api.delete_game_locally.calls(), [with_updates_dlc(false)]);
        assert!(!in_library());
    });
}

#[test]
fn offers_to_delete_the_game_s_updates_and_dlc_ticked_and_passes_the_choice_on() {
    ui_test(async {
        let api = TestApi::provide();
        api.get_local_delete_plan.always(|_| {
            Ok(LocalDeletePlan {
                total_bytes: Some(1),
                updates_dlc: Some(LocalDeletePlanUpdatesDlc {
                    paths: vec![
                        "E:\\Emulation\\Updates and DLC\\PS3\\dev_hdd0\\game\\BLUS30443".into(),
                    ],
                    total_bytes: None,
                }),
                ..plan("rom:a", LocalDeletePlanKind::Files, &["D:\\roms\\A.ps3"])
            })
        });
        api.delete_game_locally.always(|_| {
            Ok(LocalDeleteResult {
                ok: true,
                kind: Some(LocalDeletePlanKind::Files),
                removed: Some(true),
                message: "Moved Game A and its updates and DLC to the Recycle Bin".into(),
            })
        });
        start_local_delete(&game(), None).await;
        let modal = top_confirm();
        let option = modal.option.expect("a switch for the updates and DLC");
        assert_eq!(option.label, "Also delete its updates and DLC");
        assert!(option.checked);
        assert_contains(&modal.message, "Its updates and DLC");
        (modal.on_confirm)(true);
        settle().await;
        assert_eq!(api.delete_game_locally.calls(), [with_updates_dlc(true)]);

        UI_STORE.close_all();
        start_local_delete(&game(), None).await;
        (top_confirm().on_confirm)(false);
        settle().await;
        assert_eq!(
            api.delete_game_locally.calls(),
            [with_updates_dlc(true), with_updates_dlc(false)]
        );
    });
}

#[test]
fn names_the_settings_button_for_xbox_and_keeps_the_record_after_the_uninstaller_opens() {
    ui_test(async {
        let api = TestApi::provide();
        api.get_local_delete_plan.resolve_once(LocalDeletePlan {
            store_name: Some("Xbox".into()),
            opens: Some(LocalDeletePlanOpens::Settings),
            ..plan("xbox:a", LocalDeletePlanKind::Store, &[])
        });
        start_local_delete(&game(), None).await;
        assert_eq!(
            top_confirm().confirm_label.as_deref(),
            Some("Open Windows Settings")
        );
        api.get_local_delete_plan.resolve_once(plan(
            "rom:a",
            LocalDeletePlanKind::Uninstaller,
            &["D:/A/unins000.exe"],
        ));
        api.delete_game_locally.resolve_once(LocalDeleteResult {
            ok: true,
            kind: Some(LocalDeletePlanKind::Uninstaller),
            removed: Some(false),
            message: "Game A's uninstaller is open".into(),
        });
        library_with_game();
        let (removed, callback) = on_removed();
        start_local_delete(&game(), callback).await;
        (top_confirm().on_confirm)(false);
        settle().await;
        assert_eq!(
            toasts().last().map(String::as_str),
            Some("success:Game A's uninstaller is open")
        );
        assert!(in_library());
        assert!(!removed.get());
    });
}

#[test]
fn offers_only_remove_from_library_when_nothing_can_be_deleted_safely() {
    ui_test(async {
        let api = TestApi::provide();
        api.get_local_delete_plan.resolve_once(LocalDeletePlan {
            reason: Some("The game is at the top of a drive".into()),
            ..plan("manual:a", LocalDeletePlanKind::RemoveOnly, &[])
        });
        start_local_delete(&game(), None).await;
        let modal = top_confirm();
        assert_eq!(modal.title, "Remove from library");
        assert_contains(&modal.message, "top of a drive");
        assert_eq!(api.delete_game_locally.count(), 0);
    });
}
