//! The port of steamDlc.test.ts.

use std::collections::HashMap;

use playout_shared::types::{
    Game, InstallResult, PlayOutEvent, SteamDlcAppliedPayload, SteamDlcInfo, SteamDlcItem,
    SteamDlcResult,
};
use serde_json::{json, Value};

use super::install_queue_tests::{self, toasts};
use super::steam_dlc::{
    self, can_manage_steam_dlc, choice_changed, disabled_from, dlc_description, initial_choice,
    install_steam_game, picks_steam_dlc,
};
use super::streaming_tests::api::TestApi;
use super::ui::SteamDlcMode::{Install, Manage};
use crate::testing::ui_test;

fn item(app_id: i64) -> SteamDlcItem {
    SteamDlcItem {
        app_id,
        name: format!("DLC {app_id}"),
        size_bytes: Some(2 * 1024_i64.pow(3)),
        owned: Some(true),
        enabled: true,
        installed: false,
        pending: false,
        steam_only: false,
    }
}

fn off(app_id: i64) -> SteamDlcItem {
    SteamDlcItem {
        enabled: false,
        ..item(app_id)
    }
}

/// Only Steam's own page can change it.
fn steam_only(item: SteamDlcItem) -> SteamDlcItem {
    SteamDlcItem {
        steam_only: true,
        ..item
    }
}

fn info(dlc: Vec<SteamDlcItem>) -> SteamDlcInfo {
    SteamDlcInfo {
        game_id: "steam:10".to_string(),
        app_id: 10,
        installed: true,
        dlc,
        not_owned_count: 0,
        steam_running: true,
        blocked: None,
        planned_disabled: None,
        error: None,
    }
}

/// Cyberpunk 2077 in the Steam library, not installed, with `over` laid over it.
fn game(over: Value) -> Game {
    let mut fields = json!({ "installed": false });
    if let (Value::Object(fields), Value::Object(over)) = (&mut fields, over) {
        fields.extend(over);
    }
    install_queue_tests::game("steam:10", "Cyberpunk 2077", fields)
}

fn choice<const N: usize>(choice: [(i64, bool); N]) -> HashMap<i64, bool> {
    HashMap::from(choice)
}

fn install_started() -> InstallResult {
    InstallResult {
        ok: true,
        error: None,
        queued: None,
    }
}

fn dlc_result(ok: bool, error: Option<&str>) -> SteamDlcResult {
    SteamDlcResult {
        ok,
        error: error.map(str::to_string),
        planned: ok.then_some(true),
        restarted_steam: None,
    }
}

// describe('steam DLC choice helpers')

#[test]
fn starts_install_picks_from_the_planned_choice_else_all_on_and_manage_dlc_from_steam() {
    let list = || vec![off(1), item(2), steam_only(off(3))];
    assert_eq!(
        initial_choice(&info(list()), Manage),
        choice([(1, false), (2, true), (3, false)])
    );
    let not_installed = SteamDlcInfo {
        installed: false,
        ..info(list())
    };
    assert_eq!(
        initial_choice(&not_installed, Install),
        choice([(1, true), (2, true), (3, false)])
    );
    let planned = SteamDlcInfo {
        planned_disabled: Some(vec![2]),
        ..info(list())
    };
    let picks = initial_choice(&planned, Install);
    assert_eq!(picks.get(&1), Some(&true));
    assert_eq!(picks.get(&2), Some(&false));
}

#[test]
fn turns_off_the_switched_off_dlc_and_keeps_what_steam_has_for_steam_only_ones() {
    let info = info(vec![item(1), item(2), steam_only(off(3))]);
    assert_eq!(
        disabled_from(&info, &choice([(1, false), (2, true), (3, true)])),
        [1, 3]
    );
}

#[test]
fn sees_a_change_only_when_a_switchable_dlc_differs_from_steam() {
    let info = info(vec![item(1), off(2)]);
    assert!(!choice_changed(&info, &choice([(1, true), (2, false)])));
    assert!(choice_changed(&info, &choice([(1, false), (2, false)])));
}

#[test]
fn describes_size_no_download_steam_only_and_the_manage_dlc_badges() {
    ui_test(async {
        let installed = || SteamDlcItem {
            installed: true,
            ..item(1)
        };
        assert_eq!(dlc_description(&item(1), Install), "2.0 GB");
        let no_download = SteamDlcItem {
            size_bytes: None,
            ..item(1)
        };
        assert_eq!(
            dlc_description(&no_download, Install),
            "No download (turns its content on or off)"
        );
        assert_eq!(
            dlc_description(&steam_only(item(1)), Install),
            "2.0 GB · Change it in Steam"
        );
        assert_eq!(dlc_description(&installed(), Manage), "2.0 GB · Installed");
        let pending = SteamDlcItem {
            pending: true,
            ..installed()
        };
        assert_eq!(
            dlc_description(&pending, Manage),
            "2.0 GB · Change waiting for Steam"
        );
        assert_eq!(dlc_description(&installed(), Install), "2.0 GB");
    });
}

#[test]
fn offers_the_picker_for_a_local_steam_game_to_install_and_manage_dlc_once_installed() {
    let plain = game(json!({}));
    let installed = game(json!({ "installed": true }));
    let epic = game(json!({ "source": "epic" }));
    let remote = game(json!({
        "installed": true,
        "remote": {
            "hostId": "h",
            "hostName": "Den",
            "hostGameId": "steam:10",
            "streamable": true,
            "downloadable": false
        }
    }));
    assert!(picks_steam_dlc(Some(&plain)));
    assert!(!picks_steam_dlc(Some(&installed)));
    assert!(!picks_steam_dlc(Some(&epic)));
    assert!(can_manage_steam_dlc(Some(&installed)));
    assert!(!can_manage_steam_dlc(Some(&remote)));
    assert!(!can_manage_steam_dlc(Some(&plain)));
}

// describe('installSteamGame')

#[test]
fn installs_then_saves_the_dlc_turned_off() {
    ui_test(async {
        let api = TestApi::provide();
        api.install_game.resolve_once(install_started());
        api.set_steam_dlc.resolve_once(dlc_result(true, None));
        install_steam_game(&game(json!({})), &[5, 6]).await;
        assert_eq!(api.install_game.calls(), ["steam:10"]);
        assert_eq!(
            api.set_steam_dlc.calls(),
            [("steam:10".to_string(), vec![5, 6])]
        );
        assert_eq!(toasts(), ["info:Installing Cyberpunk 2077 through Steam…"]);
    });
}

#[test]
fn sends_every_dlc_on_too_it_replaces_an_older_choice_and_nothing_when_the_install_was_refused() {
    ui_test(async {
        let api = TestApi::provide();
        api.install_game.resolve_once(install_started());
        api.set_steam_dlc.resolve_once(dlc_result(true, None));
        install_steam_game(&game(json!({})), &[]).await;
        assert_eq!(
            api.set_steam_dlc.calls(),
            [("steam:10".to_string(), vec![])]
        );
        api.install_game.resolve_once(InstallResult {
            ok: false,
            error: Some("Steam is not installed.".to_string()),
            queued: None,
        });
        install_steam_game(&game(json!({})), &[5]).await;
        // Still the first call only.
        assert_eq!(api.set_steam_dlc.count(), 1);
        assert!(toasts().contains(&"error:Steam is not installed.".to_string()));
    });
}

#[test]
fn toasts_a_dlc_choice_that_could_not_be_saved() {
    ui_test(async {
        let api = TestApi::provide();
        api.install_game.resolve_once(install_started());
        api.set_steam_dlc
            .resolve_once(dlc_result(false, Some("No appmanifest yet")));
        install_steam_game(&game(json!({})), &[5]).await;
        assert!(toasts().contains(&"error:No appmanifest yet".to_string()));
    });
}

// describe("'steam-dlc:applied'")

#[test]
fn toasts_the_applied_choice_or_the_error() {
    ui_test(async {
        let api = TestApi::provide();
        steam_dlc::init();
        let applied = |error: Option<&str>| {
            PlayOutEvent::SteamDlcApplied(SteamDlcAppliedPayload {
                game_id: "steam:10".to_string(),
                title: "Cyberpunk 2077".to_string(),
                ok: error.is_none(),
                error: error.map(str::to_string),
            })
        };
        api.emit(applied(None));
        api.emit(applied(Some("Steam did not close")));
        assert_eq!(
            toasts(),
            [
                "success:Cyberpunk 2077: DLC choices applied",
                "error:Steam did not close"
            ]
        );
    });
}
