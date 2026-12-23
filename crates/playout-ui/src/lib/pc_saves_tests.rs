use playout_shared::pc_saves::{PcSaveView, PcSaveViewConfirm, PcSaveViewConflict};

use super::pc_saves::{pc_save_conflict_text, pc_save_status, PcSaveStatus, PcSaveTone};
use crate::i18n::{set_language, LANGUAGE_STORE, T};
use crate::testing::*;

fn view() -> PcSaveView {
    PcSaveView {
        game_id: "manual:a".to_string(),
        feature_on: true,
        folder: Some(r"C:\Users\me\AppData\LocalLow\Team Cherry\Hollow Knight".to_string()),
        copy_dir: None,
        synced_at: None,
        copy_machine: None,
        pending: false,
        error: None,
        conflict: None,
        confirm: None,
        running: false,
    }
}

fn conflict() -> PcSaveViewConflict {
    PcSaveViewConflict {
        local_at: "2026-11-20T10:00:00Z".to_string(),
        cloud_at: "2026-11-21T10:00:00Z".to_string(),
        cloud_device: "DESK".to_string(),
        gone: None,
    }
}

/// The translator of the language shown now.
fn t() -> T {
    LANGUAGE_STORE.get_state().t.clone()
}

fn status(view: PcSaveView) -> PcSaveStatus {
    pc_save_status(&view, &t(), "HK").expect("a status")
}

#[test]
fn pc_save_status_says_nothing_without_a_folder_and_each_state_in_turn() {
    ui_test(async {
        let no_folder = PcSaveView {
            folder: None,
            ..view()
        };
        assert_eq!(pc_save_status(&no_folder, &t(), "HK"), None);
        assert_eq!(status(view()).text, "Not copied yet.");
        let off = status(PcSaveView {
            feature_on: false,
            ..view()
        });
        assert!(off.text.contains("Settings › Library"), "{}", off.text);
        let pending = status(PcSaveView {
            pending: true,
            ..view()
        });
        assert_eq!(pending.text, "Waiting to be copied.");
        let error = status(PcSaveView {
            error: Some("locked".to_string()),
            ..view()
        });
        assert_eq!(
            error,
            PcSaveStatus {
                text: "Could not copy: locked".to_string(),
                tone: Some(PcSaveTone::Warn)
            }
        );
        let running = status(PcSaveView {
            running: true,
            error: Some("x".to_string()),
            ..view()
        });
        assert!(running.text.contains("running"), "{}", running.text);
        let synced = status(PcSaveView {
            synced_at: Some("2026-11-20T10:00:00Z".to_string()),
            copy_machine: Some("DESK".to_string()),
            ..view()
        });
        assert!(synced.text.contains("DESK"), "{}", synced.text);
        let in_conflict = status(PcSaveView {
            conflict: Some(conflict()),
            ..view()
        });
        assert_eq!(in_conflict.tone, Some(PcSaveTone::Warn));
        let confirm = status(PcSaveView {
            confirm: Some(PcSaveViewConfirm {
                machine: "DESK".to_string(),
                title: String::new(),
            }),
            ..view()
        });
        assert!(
            confirm
                .text
                .contains("DESK copied for a game with the same name (HK)"),
            "{}",
            confirm.text
        );
    });
}

#[test]
fn tells_the_two_sides_of_a_conflict_in_spanish_too() {
    ui_test(async {
        let text = pc_save_conflict_text(&conflict(), &t());
        assert!(text.contains("from DESK"), "{text}");
        set_language("es");
        let text = pc_save_conflict_text(&conflict(), &t());
        assert!(text.contains("desde DESK"), "{text}");
    });
}
