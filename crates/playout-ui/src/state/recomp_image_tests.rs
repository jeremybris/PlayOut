//! The port of recompImage.test.ts.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use playout_shared::recomp::{
    RecompDeleteChoice, RecompHeldImage, RecompHeldState, RecompImageOffer, RecompOriginalImage,
    RecompUnpackedFolder,
};

use super::recomp_image::{
    self, delete_to_send, dismiss_recomp_held, dismiss_recomp_image_offer, held_ask_key,
    initial_delete_choice, next_recomp_held, next_recomp_image_offer, original_image_lines,
    recomp_delete_options, recomp_held_message, recomp_image_message, set_recomp_image_asking,
    undismiss_recomp_image_offer, wanted_delete_choice, RecompDeleteOption, RECOMP_HELD_STORE,
    RECOMP_IMAGE_STORE,
};
use crate::lib::run_flags::{set_session_storage, SessionStorage};
use crate::testing::ui_test;

fn offer() -> RecompImageOffer {
    RecompImageOffer {
        key: "github:shipa-2/xerenge|d:\\roms\\burnout revenge (usa).iso".into(),
        recomp_id: "github:shipa-2/xerenge".into(),
        recomp_name: "Xerenge".into(),
        game_id: "rom:xbox360:x".into(),
        game_title: "Burnout Revenge".into(),
        file_name: Some("Burnout Revenge (USA).iso".into()),
        files: vec!["Burnout Revenge (USA).iso".into()],
        total_bytes: Some(7_000_000_000),
        folder: None,
        at: "2026-11-18T10:00:00.000Z".into(),
    }
}

fn offer_at(key: &str, at: &str) -> RecompImageOffer {
    RecompImageOffer {
        key: key.into(),
        at: at.into(),
        ..offer()
    }
}

fn folder() -> RecompUnpackedFolder {
    RecompUnpackedFolder {
        path: "C:/Users/me/Games/Burnout Revenge/game".into(),
        total_bytes: Some(7_000_000_000),
        kept: false,
    }
}

fn values(options: &[RecompDeleteOption]) -> Vec<RecompDeleteChoice> {
    options.iter().map(|o| o.value).collect()
}

fn dismissed_offers() -> Vec<String> {
    RECOMP_IMAGE_STORE.with(|s| s.dismissed.to_vec())
}

fn dismissed_held() -> Vec<String> {
    RECOMP_HELD_STORE.with(|s| s.dismissed.to_vec())
}

// describe('recomp image questions')

#[test]
fn asks_the_oldest_question_not_dismissed_this_session() {
    ui_test(async {
        let a = offer_at("a", "2026-11-18T11:00:00.000Z");
        let b = offer_at("b", "2026-11-18T09:00:00.000Z");
        let both = [a.clone(), b.clone()];
        assert_eq!(next_recomp_image_offer(&both, &[]), Some(b));
        assert_eq!(next_recomp_image_offer(&both, &["b".into()]), Some(a));
        assert_eq!(
            next_recomp_image_offer(&both, &["a".into(), "b".into()]),
            None
        );
    });
}

#[test]
fn dismisses_for_the_session_and_brings_a_question_back() {
    ui_test(async {
        dismiss_recomp_image_offer("a");
        dismiss_recomp_image_offer("a");
        assert_eq!(dismissed_offers(), ["a"]);
        undismiss_recomp_image_offer("a", None);
        assert!(dismissed_offers().is_empty());
    });
}

#[test]
fn says_what_goes_its_size_and_that_the_game_stays() {
    ui_test(async {
        assert_eq!(
            recomp_image_message(&offer(), Some("6.5 GB"), None),
            "Xerenge is ready. Delete the original Burnout Revenge (USA).iso (6.5 GB)? It goes to the Recycle Bin; Burnout Revenge stays in your library and starts the recompilation."
        );
        let tracks = RecompImageOffer {
            file_name: Some("Game.cue".into()),
            files: vec![
                "Game.cue".into(),
                "Game (Track 1).bin".into(),
                "Game (Track 2).bin".into(),
            ],
            ..offer()
        };
        let message = recomp_image_message(&tracks, None, None);
        assert!(
            message.starts_with(
                "Xerenge is ready. Delete the original Game.cue and 2 more files of it? "
            ),
            "{message}"
        );
    });
}

#[test]
fn brings_a_question_back_with_the_choice_the_page_picked() {
    ui_test(async {
        undismiss_recomp_image_offer("a", Some(RecompDeleteChoice::DeleteFolder));
        let choices: Vec<_> = RECOMP_IMAGE_STORE.with(|s| {
            s.choices
                .iter()
                .map(|(key, choice)| (key.clone(), *choice))
                .collect()
        });
        assert_eq!(
            choices,
            [("a".to_string(), RecompDeleteChoice::DeleteFolder)]
        );
    });
}

#[test]
fn opens_a_question_sent_before_the_ask_replies_with_the_choice_the_page_picked() {
    ui_test(async {
        let o = RecompImageOffer {
            key: "a".into(),
            ..offer()
        };
        undismiss_recomp_image_offer("a", Some(RecompDeleteChoice::Delete));
        set_recomp_image_asking(&o.recomp_id, Some(RecompDeleteChoice::DeleteFolder));
        // The question arrives before the reply: the page's new choice wins over an older one.
        assert_eq!(
            RECOMP_IMAGE_STORE.with(|s| wanted_delete_choice(s, &o)),
            Some(RecompDeleteChoice::DeleteFolder)
        );
        undismiss_recomp_image_offer("a", Some(RecompDeleteChoice::DeleteFolder));
        set_recomp_image_asking(&o.recomp_id, None);
        assert!(RECOMP_IMAGE_STORE.with(|s| s.asking.is_empty()));
        assert_eq!(
            RECOMP_IMAGE_STORE.with(|s| wanted_delete_choice(s, &o)),
            Some(RecompDeleteChoice::DeleteFolder)
        );
        let b = RecompImageOffer {
            key: "b".into(),
            ..offer()
        };
        assert_eq!(
            RECOMP_IMAGE_STORE.with(|s| wanted_delete_choice(s, &b)),
            None
        );
    });
}

#[test]
fn sends_only_the_choice_the_player_picked_while_the_question_still_offers_it() {
    ui_test(async {
        let folder = folder();
        let both = recomp_delete_options(Some("BR.iso"), Some(&folder));
        let folder_only = recomp_delete_options(None, Some(&folder));
        assert_eq!(
            delete_to_send(&both, RecompDeleteChoice::Delete),
            Some(RecompDeleteChoice::Delete)
        );
        // The image part went while the dialog was open: Delete must not turn into deleting the folder.
        assert_eq!(
            delete_to_send(&folder_only, RecompDeleteChoice::Delete),
            None
        );
        assert_eq!(
            delete_to_send(&folder_only, RecompDeleteChoice::DeleteBoth),
            None
        );
        assert_eq!(
            delete_to_send(&folder_only, RecompDeleteChoice::DeleteFolder),
            Some(RecompDeleteChoice::DeleteFolder)
        );
    });
}

#[test]
fn offers_the_dropdown_entries_for_what_may_go_the_disc_image_first() {
    ui_test(async {
        let folder = folder();
        assert_eq!(
            values(&recomp_delete_options(Some("BR.iso"), None)),
            [RecompDeleteChoice::Delete]
        );
        let folder_only = recomp_delete_options(None, Some(&folder));
        assert_eq!(values(&folder_only), [RecompDeleteChoice::DeleteFolder]);
        let both = recomp_delete_options(Some("BR.iso"), Some(&folder));
        let labels: Vec<&str> = both.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Delete the disc image",
                "Delete the unpacked game folder",
                "Delete both"
            ]
        );
        assert_eq!(
            initial_delete_choice(&both, None),
            RecompDeleteChoice::Delete
        );
        assert_eq!(
            initial_delete_choice(&both, Some(RecompDeleteChoice::DeleteBoth)),
            RecompDeleteChoice::DeleteBoth
        );
        assert_eq!(
            initial_delete_choice(&folder_only, Some(RecompDeleteChoice::Delete)),
            RecompDeleteChoice::DeleteFolder
        );
    });
}

#[test]
fn names_the_unpacked_folder_its_size_and_what_a_reinstall_needs() {
    ui_test(async {
        let with_folder = RecompImageOffer {
            folder: Some(folder()),
            ..offer()
        };
        let message = recomp_image_message(&with_folder, Some("6.5 GB"), Some("6.5 GB"));
        assert!(
            message.ends_with(
                "starts the recompilation. The copy PlayOut unpacked for the setup program, C:/Users/me/Games/Burnout Revenge/game (6.5 GB), is no longer used either: pick what to delete."
            ),
            "{message}"
        );
        let folder_only = RecompImageOffer {
            file_name: None,
            files: Vec::new(),
            total_bytes: None,
            folder: Some(folder()),
            ..offer()
        };
        assert_eq!(
            recomp_image_message(&folder_only, None, Some("6.5 GB")),
            "Xerenge no longer uses the copy of Burnout Revenge PlayOut unpacked for its setup program: C:/Users/me/Games/Burnout Revenge/game (6.5 GB). Delete it? It goes to the Recycle Bin; installing the game again with the setup unpacks it again from the disc image."
        );
    });
}

#[test]
fn describes_what_the_delete_of_the_page_and_settings_lets_go_and_a_keep_answered_before() {
    ui_test(async {
        let folder = RecompUnpackedFolder {
            path: "C:/Games/Burnout Revenge/game".into(),
            total_bytes: Some(3),
            kept: true,
        };
        let lines = original_image_lines(
            "Xerenge",
            &RecompOriginalImage {
                recomp_id: "x".into(),
                file_name: Some("Burnout Revenge (USA).iso".into()),
                kept: false,
                folder: Some(folder),
            },
            Some("3 B"),
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "Xerenge no longer needs Burnout Revenge (USA).iso. You can move it to the Recycle Bin; the game stays in your library and starts the recompilation."
        );
        assert!(
            lines[1].contains("C:/Games/Burnout Revenge/game (3 B)."),
            "{}",
            lines[1]
        );
        assert!(lines[1].ends_with("You chose to keep it before."));
        let kept = original_image_lines(
            "Xerenge",
            &RecompOriginalImage {
                recomp_id: "x".into(),
                file_name: Some("a.iso".into()),
                kept: true,
                folder: None,
            },
            None,
        );
        assert_eq!(kept.len(), 1);
        assert!(kept[0].contains("a.iso."), "{}", kept[0]);
        assert!(kept[0].ends_with("You chose to keep it before."));
    });
}

// describe('the test run after Delete: held images')

fn item() -> RecompHeldImage {
    RecompHeldImage {
        hold_id: "m3x9k2-4f7a1c".into(),
        recomp_id: "github:shipa-2/xerenge".into(),
        recomp_name: "Xerenge".into(),
        game_id: "rom:xbox360:x".into(),
        game_title: "Burnout Revenge".into(),
        file_name: Some("Burnout Revenge (USA).iso".into()),
        files: vec!["Burnout Revenge (USA).iso".into()],
        folder: None,
        state: RecompHeldState::Crashed,
        reason: Some("Xerenge closed 3 s after it started (exit code 3221225477)".into()),
        at: "2026-11-18T10:00:00.000Z".into(),
        decided_at: Some("2026-11-18T10:00:03.000Z".into()),
    }
}

#[test]
fn asks_the_oldest_verdict_never_one_still_testing_and_not_now_only_until_the_next_verdict() {
    ui_test(async {
        let testing = RecompHeldImage {
            hold_id: "aaaaaa-000001".into(),
            state: RecompHeldState::Testing,
            at: "2026-11-18T09:00:00.000Z".into(),
            ..item()
        };
        let crashed = item();
        let both = [testing, crashed.clone()];
        assert_eq!(next_recomp_held(&both, &[]), Some(crashed.clone()));
        dismiss_recomp_held(&crashed);
        let dismissed = dismissed_held();
        assert_eq!(dismissed, [held_ask_key(&crashed)]);
        assert_eq!(next_recomp_held(&both, &dismissed), None);
        // Test again gave a new verdict: asked again.
        let again = RecompHeldImage {
            state: RecompHeldState::NotTested,
            decided_at: Some("2026-11-18T11:00:00.000Z".into()),
            ..item()
        };
        assert_eq!(
            next_recomp_held(std::slice::from_ref(&again), &dismissed),
            Some(again.clone())
        );
    });
}

#[test]
fn says_a_crash_was_detected_and_that_the_recompilation_may_need_the_image() {
    ui_test(async {
        let text = recomp_held_message(&item());
        assert_eq!(text.title, "Restore the disc image?");
        assert_eq!(
            text.message,
            "Xerenge closed 3 s after it started (exit code 3221225477). A crash was detected: Xerenge may need the original Burnout Revenge (USA).iso. Restore it? It goes back where it was and Burnout Revenge is an ordinary game card again. Delete anyway moves it to the Recycle Bin."
        );
    });
}

#[test]
fn words_a_start_refused_for_another_reason_and_an_unfinished_check_neutrally() {
    ui_test(async {
        let refused = recomp_held_message(&RecompHeldImage {
            state: RecompHeldState::NotTested,
            reason: Some("Xerenge is already running.".into()),
            ..item()
        });
        assert_eq!(refused.title, "Could not check the disc image");
        assert!(refused.message.contains("could not start Xerenge"));
        assert!(refused
            .message
            .contains("Xerenge is already running. It is kept aside"));
        assert!(!refused.message.contains("crash"));
        let interrupted = recomp_held_message(&RecompHeldImage {
            state: RecompHeldState::Interrupted,
            reason: None,
            ..item()
        });
        assert_eq!(interrupted.title, "Finish checking the disc image?");
        assert!(interrupted
            .message
            .contains("did not finish (PlayOut closed)"));
        let folder = recomp_held_message(&RecompHeldImage {
            file_name: None,
            folder: Some("C:\\Games\\Burnout Revenge\\game".into()),
            files: vec!["game".into()],
            ..item()
        });
        assert_eq!(folder.title, "Restore the game folder?");
        assert!(!folder.message.contains("game card"));
    });
}

// describe('Not now kept for the run')

/// The stubbed `sessionStorage` of the original.
#[derive(Default)]
struct Kept(RefCell<BTreeMap<String, String>>);

impl SessionStorage for Kept {
    fn get_item(&self, key: &str) -> Option<String> {
        self.0.borrow().get(key).cloned()
    }
    fn set_item(&self, key: &str, value: &str) {
        self.0
            .borrow_mut()
            .insert(key.to_string(), value.to_string());
    }
    fn remove_item(&self, key: &str) {
        self.0.borrow_mut().remove(key);
    }
}

#[test]
fn survives_the_page_loading_again_a_return_from_parking_neither_question_comes_back() {
    let kept = Rc::new(Kept::default());
    ui_test({
        let kept = kept.clone();
        async move {
            set_session_storage(Some(kept));
            recomp_image::init();
            dismiss_recomp_image_offer("zelda-iso");
            dismiss_recomp_held(&RecompHeldImage {
                hold_id: "aaaaaa-000002".into(),
                ..item()
            });
        }
    });
    // The page loads again: a new window (every window-local starts over), only the session storage is left.
    ui_test(async move {
        set_session_storage(Some(kept));
        recomp_image::init();
        assert!(dismissed_offers().contains(&"zelda-iso".to_string()));
        assert!(dismissed_held().contains(&"aaaaaa-000002@2026-11-18T10:00:03.000Z".to_string()));
    });
}
