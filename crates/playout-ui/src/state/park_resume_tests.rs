//! The port of parkResume.test.ts.

use std::rc::Rc;

use playout_shared::types::{ParkResumeModal, ParkResumeState};
use serde_json::json;

use super::local_delete_tests::api::TestApi;
use super::park_resume::{
    apply_park_resume_state, mark_shown_when_closed, resume_modals_of, resume_parked_place,
    start_park_resume_sync, RESUME_PUSH_MS,
};
use super::ui::{LibraryFiltersPatch, Modal, OpenModal, QuickpanelFocus, RecompFocus, UI_STORE};
use crate::lib::run_flags::{reset_run_flags, shown_this_run};
use crate::testing::{advance, ui_test};

fn detail(game_id: &str) -> ParkResumeModal {
    ParkResumeModal::Detail {
        game_id: game_id.into(),
    }
}

fn settings(section: &str) -> ParkResumeModal {
    ParkResumeModal::Settings {
        section: Some(section.into()),
    }
}

fn search_for(query: &str) {
    UI_STORE.set_library_filters(LibraryFiltersPatch {
        query: Some(query.into()),
        ..Default::default()
    });
}

/// The open pages, as the core would keep them.
fn open_pages() -> Vec<ParkResumeModal> {
    UI_STORE.with(|s| resume_modals_of(&s.modals))
}

// describe('park resume state')

#[test]
fn keeps_the_pages_that_open_again_from_their_ids_in_order_and_nothing_else() {
    ui_test(async {
        let modals = [
            Modal::Detail {
                game_id: "steam:1".into(),
            },
            Modal::Confirm {
                title: "x".into(),
                message: "y".into(),
                confirm_label: None,
                cancel_label: None,
                danger: None,
                option: None,
                on_confirm: Rc::new(|_| {}),
            },
            Modal::Settings {
                section: Some("system".into()),
            },
            Modal::LaunchError {
                game_id: "g".into(),
                // PORT-NOTE: the original's made-up kind 'x' is no LaunchErrorKind; which one it is does not matter.
                error: serde_json::from_value(json!({ "kind": "failed", "message": "m" }))
                    .expect("a launch error"),
                launch_option_id: None,
            },
            Modal::Recomp {
                game_id: "g".into(),
                focus: Some(RecompFocus::Files),
                recomp_id: Some("r".into()),
            },
            Modal::Quickpanel {
                focus: Some(QuickpanelFocus::Downloads),
            },
            Modal::FirstStartHosts {
                hosts: Default::default(),
            },
        ];
        let modals: Vec<OpenModal> = (1i64..)
            .zip(modals)
            .map(|(id, modal)| OpenModal { id, modal })
            .collect();
        assert_eq!(
            resume_modals_of(&modals),
            [
                detail("steam:1"),
                settings("system"),
                ParkResumeModal::Recomp {
                    game_id: "g".into(),
                    recomp_id: Some("r".into()),
                },
                ParkResumeModal::Quickpanel,
            ]
        );
    });
}

#[test]
fn opens_the_pages_again_and_puts_the_search_back() {
    ui_test(async {
        UI_STORE.close_all();
        apply_park_resume_state(Some(ParkResumeState {
            modals: vec![detail("steam:1"), settings("input")],
            search: "zelda".into(),
        }));
        assert_eq!(open_pages(), [detail("steam:1"), settings("input")]);
        assert_eq!(UI_STORE.with(|s| s.library.query.clone()), "zelda");
        apply_park_resume_state(None);
        assert_eq!(UI_STORE.with(|s| s.modals.len()), 2);
    });
}

#[test]
fn sends_the_place_to_main_when_it_changes_at_most_every_few_hundred_ms() {
    ui_test(async {
        let api = TestApi::provide();
        api.set_park_resume_state.always(|_| Ok(()));
        UI_STORE.close_all();
        let stop = start_park_resume_sync();
        UI_STORE.open_modal(Modal::Detail {
            game_id: "a".into(),
        });
        search_for("q");
        assert_eq!(api.set_park_resume_state.count(), 0);
        advance(RESUME_PUSH_MS).await;
        assert_eq!(
            api.set_park_resume_state.calls(),
            [ParkResumeState {
                modals: vec![detail("a")],
                search: "q".into(),
            }]
        );
        // A change that leaves the same place sends nothing.
        search_for("q");
        advance(RESUME_PUSH_MS).await;
        assert_eq!(api.set_park_resume_state.count(), 1);
        stop();
    });
}

#[test]
fn sends_nothing_before_the_saved_place_is_taken_and_opened_again_then_keeps_it_current() {
    ui_test(async {
        let api = TestApi::provide();
        api.set_park_resume_state.always(|_| Ok(()));
        UI_STORE.close_all();
        search_for("");
        let answer = api.take_park_resume_state.answer_later();
        let stop = resume_parked_place();
        // A page opened while the place is still loading (the Home button's quick panel) replaces nothing in main.
        UI_STORE.open_modal(Modal::Quickpanel { focus: None });
        advance(RESUME_PUSH_MS * 3).await;
        assert_eq!(api.set_park_resume_state.count(), 0);
        let _ = answer.send(Ok(Some(ParkResumeState {
            modals: vec![detail("g")],
            search: "zelda".into(),
        })));
        // PORT-NOTE: one extra step, so the answer is taken before the clock moves on by RESUME_PUSH_MS.
        crate::testing::settle().await;
        advance(RESUME_PUSH_MS).await;
        assert_eq!(open_pages(), [ParkResumeModal::Quickpanel, detail("g")]);
        // From then on main has the place as shown.
        assert_eq!(
            api.set_park_resume_state.calls(),
            [ParkResumeState {
                modals: vec![ParkResumeModal::Quickpanel, detail("g")],
                search: "zelda".into(),
            }]
        );
        stop();
    });
}

#[test]
fn a_once_a_run_offer_counts_as_asked_only_once_it_is_closed_not_while_it_is_open() {
    ui_test(async {
        reset_run_flags();
        let id = UI_STORE.open_modal(Modal::FirstStartHosts {
            hosts: Default::default(),
        });
        mark_shown_when_closed(id, "first-start-hosts");
        // Another page opening or closing is not this one closing.
        let search = UI_STORE.open_modal(Modal::Search);
        UI_STORE.close_modal(Some(search));
        assert!(!shown_this_run("first-start-hosts"));
        UI_STORE.close_modal(Some(id));
        assert!(shown_this_run("first-start-hosts"));
        reset_run_flags();
    });
}
