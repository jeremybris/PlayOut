//! The port of upgradeMenu.test.ts.

use playout_shared::upgrades::{
    CompressState, CompressStateState, DllKindSummary, DllUpgradeState, Dlss5State,
    FoundUpscalerDll, OptiScalerState, ShaderState, UpgradeId, UpgradeProgress,
    UpgradeProgressState, UpgradeRisk, UpgradeStatus, UpscalerDllKind,
};

use super::upgrade_menu::{blocked_only, dll_hint, shader_hint, stoppable_upgrade};
use crate::testing::ui_test;

fn compressing() -> UpgradeProgress {
    UpgradeProgress {
        game_id: "steam:620".to_string(),
        upgrade: UpgradeId::Compress,
        state: UpgradeProgressState::Running,
        progress: Some(0.3),
        message: "Compressing…".to_string(),
    }
}

/// The TS passed only `blocked` and `busy`; the rest is what a plain game has.
fn status(blocked: Option<&str>, busy: Option<UpgradeId>) -> UpgradeStatus {
    UpgradeStatus {
        game_id: "steam:620".to_string(),
        gpu: None,
        risk: UpgradeRisk::default(),
        blocked: blocked.map(str::to_string),
        dlls: DllUpgradeState::default(),
        dlss5: Dlss5State::default(),
        shaders: ShaderState::default(),
        optiscaler: OptiScalerState::default(),
        compress: CompressState {
            state: CompressStateState::None,
            size: None,
            on_disk: None,
            estimated_saving: None,
            unavailable: None,
        },
        busy,
        scanning: false,
    }
}

// blockedOnly

#[test]
fn shows_only_the_reason_for_a_blocked_game_with_nothing_running() {
    assert_eq!(
        blocked_only(&status(Some("Close the game first."), None), None).as_deref(),
        Some("Close the game first.")
    );
    assert_eq!(blocked_only(&status(None, None), None), None);
}

#[test]
fn keeps_the_rows_and_so_stop_when_the_game_was_started_while_an_upgrade_runs() {
    assert_eq!(
        blocked_only(
            &status(Some("Close the game first."), Some(UpgradeId::Compress)),
            None
        ),
        None
    );
    assert_eq!(
        blocked_only(
            &status(Some("Close the game first."), None),
            Some(&compressing())
        ),
        None
    );
}

// stoppableUpgrade

#[test]
fn offers_stop_for_running_shaders_and_compression_from_the_progress_or_the_status() {
    assert_eq!(
        stoppable_upgrade(Some(&status(None, None)), Some(&compressing())),
        Some(UpgradeId::Compress)
    );
    // The menu reopened (or the app reloaded) without the progress line: the status still says what runs.
    assert_eq!(
        stoppable_upgrade(Some(&status(None, Some(UpgradeId::Shaders))), None),
        Some(UpgradeId::Shaders)
    );
    assert_eq!(
        stoppable_upgrade(Some(&status(None, Some(UpgradeId::Dlls))), None),
        None
    );
    assert_eq!(stoppable_upgrade(None, None), None);
}

// shaderHint

#[test]
fn shows_why_the_last_run_could_not_be_done_as_a_hint_before_the_date() {
    ui_test(async {
        let hint = |unavailable: Option<&str>, note: Option<&str>, compiled_at: Option<&str>| {
            shader_hint(
                &ShaderState {
                    unavailable: unavailable.map(str::to_string),
                    note: note.map(str::to_string),
                    compiled_at: compiled_at.map(str::to_string),
                },
                |iso| iso.chars().take(10).collect(),
            )
        };
        assert_eq!(
            hint(None, Some("SCSKiller doesn't list this game"), None),
            "SCSKiller doesn't list this game"
        );
        assert_eq!(
            hint(Some("Not available for Intel graphics"), Some("x"), None),
            "Not available for Intel graphics"
        );
        assert_eq!(
            hint(None, None, Some("2026-11-19T10:00:00.000Z")),
            "Done 2026-11-19"
        );
        assert_eq!(hint(None, None, None), "Removes shader stutter");
    });
}

// dllHint

fn found() -> Vec<FoundUpscalerDll> {
    vec![FoundUpscalerDll {
        kind: UpscalerDllKind::Dlss,
        rel_path: "x.dll".to_string(),
        version: Some("1.0.0.0".to_string()),
        swapped: false,
    }]
}

fn kind(
    kind: UpscalerDllKind,
    version: &str,
    latest: Option<&str>,
    updatable: bool,
) -> DllKindSummary {
    DllKindSummary {
        kind,
        version: Some(version.to_string()),
        latest: latest.map(str::to_string),
        updatable,
    }
}

fn hint(found: Vec<FoundUpscalerDll>, kinds: Vec<DllKindSummary>) -> String {
    dll_hint(&DllUpgradeState {
        found,
        kinds,
        ..Default::default()
    })
}

#[test]
fn sums_up_every_kind_the_ones_to_update_with_friendly_versions_then_the_others_by_name() {
    ui_test(async {
        assert_eq!(
            hint(
                found(),
                vec![
                    kind(UpscalerDllKind::FsrDx12, "3.1.4", Some("3.1.4"), false),
                    kind(UpscalerDllKind::Dlss, "3.5.10", Some("310.9.16"), true),
                    kind(UpscalerDllKind::Xess, "1.3.0.28", Some("2.0.2.68"), false),
                ]
            ),
            "DLSS 3.5 → 310.9 · FSR · XeSS"
        );
    });
}

#[test]
fn keeps_the_full_versions_when_the_short_ones_read_the_same_and_names_a_shared_kind_once() {
    ui_test(async {
        assert_eq!(
            hint(
                found(),
                vec![
                    kind(UpscalerDllKind::FsrDx12, "3.1.1", Some("3.1.4"), true),
                    kind(UpscalerDllKind::FsrVk, "3.1.4", Some("3.1.4"), false),
                ]
            ),
            "FSR 3.1.1 → 3.1.4"
        );
    });
}

#[test]
fn says_up_to_date_only_when_every_newest_version_is_known() {
    ui_test(async {
        let dlss =
            |latest: Option<&str>| vec![kind(UpscalerDllKind::Dlss, "310.9.16", latest, false)];
        assert_eq!(hint(found(), dlss(Some("310.9.16"))), "Up to date");
        assert_eq!(hint(found(), dlss(None)), "Newest versions unknown");
        assert_eq!(hint(Vec::new(), Vec::new()), "None in this game");
    });
}
