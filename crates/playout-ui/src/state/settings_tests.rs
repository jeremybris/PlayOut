//! The port of settings.test.ts.

use std::sync::Arc;

use playout_shared::api::ApiError;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    MusicSettings, MusicSettingsGameStart, MusicSettingsPatch, PlayOutEvent, Settings,
    SettingsPatch,
};

use super::install_queue_tests::api::TestApi;
use super::settings::{self, keep_unchanged, merge_settings, receive_settings, SETTINGS_STORE};
use crate::store::Shared;
use crate::testing::ui_test;

fn music(patch: MusicSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        music: Some(patch),
        ..Default::default()
    }
}

fn volume(volume: f64) -> SettingsPatch {
    music(MusicSettingsPatch {
        volume: Some(volume),
        ..Default::default()
    })
}

fn folder(folder: &str) -> SettingsPatch {
    music(MusicSettingsPatch {
        folder: Some(Some(folder.to_string())),
        ..Default::default()
    })
}

fn saved(patch: &SettingsPatch) -> Settings {
    merge_settings(&default_settings(), patch)
}

fn shown() -> Shared<Settings> {
    SETTINGS_STORE
        .get_state()
        .settings
        .clone()
        .expect("settings")
}

fn shown_music() -> MusicSettings {
    shown().music.clone()
}

/// `beforeEach`: the module imported, with loaded default settings in its store.
fn set_up() -> Arc<TestApi> {
    let api = TestApi::provide();
    settings::init();
    SETTINGS_STORE.set_state(|s| {
        s.settings = Some(Shared::new(default_settings()));
        s.loaded = true;
        s.load_failed = false;
    });
    api
}

// describe("settings store: 'settings:changed' from the other window")

#[test]
fn listens_to_settings_changed() {
    ui_test(async {
        let api = set_up();
        // PORT-NOTE: the original looked the listener up in its mock; here the event reaches the store.
        api.emit(PlayOutEvent::SettingsChanged(saved(&volume(0.1))));
        assert_eq!(shown_music().volume, 0.1);
    });
}

#[test]
fn takes_the_music_folder_game_start_choice_and_volume_changed_in_playout_without_a_reload() {
    ui_test(async {
        let api = set_up();
        let next = saved(&music(MusicSettingsPatch {
            folder: Some(Some("D:\\Music".to_string())),
            game_start: Some(MusicSettingsGameStart::Play),
            volume: Some(0.3),
            ..Default::default()
        }));
        api.emit(PlayOutEvent::SettingsChanged(next));
        let music = shown_music();
        assert_eq!(music.folder.as_deref(), Some("D:\\Music"));
        assert_eq!(music.game_start, MusicSettingsGameStart::Play);
        assert_eq!(music.volume, 0.3);
        assert_eq!(api.get_settings.count(), 0);
    });
}

#[test]
fn fills_a_store_that_had_not_loaded_yet() {
    ui_test(async {
        let _api = set_up();
        SETTINGS_STORE.set_state(|s| {
            s.settings = None;
            s.loaded = false;
        });
        receive_settings(saved(&volume(0.9)));
        let state = SETTINGS_STORE.get_state();
        assert!(state.loaded);
        assert!(!state.load_failed);
        assert_eq!(shown_music().volume, 0.9);
    });
}

#[test]
fn keeps_this_windows_unanswered_change_on_top_of_an_older_saved_state() {
    ui_test(async {
        let api = set_up();
        let answer = api.update_settings.answer_later();
        let update = SETTINGS_STORE.update(volume(0.2));
        // The other window saved something else meanwhile.
        receive_settings(saved(&folder("E:\\Songs")));
        let music_now = shown_music();
        assert_eq!(music_now.volume, 0.2);
        assert_eq!(music_now.folder.as_deref(), Some("E:\\Songs"));
        let both = music(MusicSettingsPatch {
            folder: Some(Some("E:\\Songs".to_string())),
            volume: Some(0.2),
            ..Default::default()
        });
        assert!(answer.send(Ok(saved(&both))).is_ok());
        assert!(update.await);
        assert_eq!(api.update_settings.calls(), [volume(0.2)]);
        // Answered: the next event is taken as it is.
        receive_settings(saved(&volume(0.5)));
        assert_eq!(shown_music().volume, 0.5);
    });
}

#[test]
fn keeps_the_objects_of_sections_that_did_not_change_drafts_keyed_on_them_are_not_reset() {
    ui_test(async {
        let _api = set_up();
        let before = shown();
        receive_settings(saved(&volume(0.4)));
        let after = shown();
        assert_eq!(after.music.volume, 0.4);
        // PORT-NOTE: sections are values: what a draft is keyed on compares them by content (keep_unchanged).
        assert_ne!(after.music, before.music);
        assert_eq!(after.performance, before.performance);
        assert_eq!(after.input, before.input);
        // Nothing changed at all: the same object, so nothing re-renders.
        receive_settings(saved(&volume(0.4)));
        assert!(Shared::ptr_eq(&shown(), &after));
        assert_eq!(*keep_unchanged(None, Settings::clone(&after)), *after);
    });
}

#[test]
fn a_failed_save_falls_back_to_the_saved_state_keeping_a_change_that_arrived_meanwhile() {
    ui_test(async {
        let api = set_up();
        let answer = api.update_settings.answer_later();
        let update = SETTINGS_STORE.update(volume(0.7));
        assert_eq!(shown_music().volume, 0.7);
        receive_settings(saved(&folder("F:\\Tunes")));
        assert!(answer.send(Err(ApiError::new("rejected"))).is_ok());
        // It answers false (never fails), so a caller holds back its success toast and rescan.
        assert!(!update.await);
        let music = shown_music();
        assert_eq!(music.folder.as_deref(), Some("F:\\Tunes"));
        assert_eq!(music.volume, default_settings().music.volume);
    });
}
