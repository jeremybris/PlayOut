//! The port of ui.test.ts.

use std::cell::Cell;
use std::rc::Rc;

use super::ui::{
    hold_event_toasts, release_event_toasts, show_event_toast, show_for_notice_event, EventToast,
    LibraryFilters, LibraryFiltersPatch, Modal, ModalType, RecompFocus, SettingsSection,
    SETTINGS_SECTIONS, UI_STORE,
};
use crate::lib::library_view::{LibrarySort, LIBRARY_ALL_TAB, LIBRARY_SETTINGS_TAB};
use crate::testing::{advance, ui_test};

fn show_tab(tab: &str) {
    UI_STORE.set_library_filters(LibraryFiltersPatch {
        tab: Some(tab.to_string()),
        ..Default::default()
    });
}

fn settings(section: Option<&str>) -> Modal {
    Modal::Settings {
        section: section.map(str::to_string),
    }
}

fn recomp(game_id: &str, focus: Option<RecompFocus>) -> Modal {
    Modal::Recomp {
        game_id: game_id.to_string(),
        focus,
        recomp_id: None,
    }
}

fn modal_types() -> Vec<ModalType> {
    UI_STORE.with(|s| s.modals.iter().map(|open| open.modal.type_()).collect())
}

/// The section and the number of the Settings tab's request.
fn tab_request() -> Option<(Option<String>, i64)> {
    UI_STORE.with(|s| {
        s.settings_tab_request
            .as_ref()
            .map(|request| (request.section.clone(), request.n))
    })
}

fn section_at(section: SettingsSection) -> usize {
    SETTINGS_SECTIONS
        .iter()
        .position(|other| *other == section)
        .expect("a section")
}

fn event_toast(text: &str) -> Option<EventToast> {
    Some(EventToast {
        text: text.to_string(),
        ..Default::default()
    })
}

fn texts() -> Vec<String> {
    UI_STORE.with(|s| s.toasts.iter().map(|toast| toast.text.clone()).collect())
}

// describe('openModal: Settings while the Library shows its Settings tab')
// PORT-NOTE: every test has a window of its own, so the original's beforeEach has nothing to put back.

#[test]
fn goes_to_the_tab_its_section_instead_of_opening_a_second_settings_menu() {
    ui_test(async {
        show_tab(LIBRARY_SETTINGS_TAB);
        assert_eq!(UI_STORE.open_modal(settings(Some("metadata"))), 0);
        assert!(modal_types().is_empty());
        let (section, first) = tab_request().expect("a request");
        assert_eq!(section.as_deref(), Some("metadata"));
        // A second ask is a new request (the same section asked again still moves focus there).
        UI_STORE.open_modal(settings(Some("metadata")));
        assert_ne!(tab_request().expect("a request").1, first);
        UI_STORE.clear_settings_tab_request();
        assert_eq!(tab_request(), None);
    });
}

#[test]
fn opens_the_settings_modal_on_any_other_tab() {
    ui_test(async {
        show_tab(LIBRARY_ALL_TAB);
        assert!(UI_STORE.open_modal(settings(None)) > 0);
        assert_eq!(modal_types(), [ModalType::Settings]);
        assert_eq!(tab_request(), None);
    });
}

#[test]
fn leaves_other_modals_alone_on_the_settings_tab() {
    ui_test(async {
        show_tab(LIBRARY_SETTINGS_TAB);
        assert!(UI_STORE.open_modal(Modal::Addgames) > 0);
        assert_eq!(modal_types(), [ModalType::Addgames]);
    });
}

// describe('showInLibrary: a chip on a game page')

#[test]
fn opens_all_games_with_just_that_filter_on_the_games_card_closing_every_modal() {
    ui_test(async {
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            tab: Some("steam".to_string()),
            query: Some("zelda".to_string()),
            genres: Some(vec!["RPG".to_string()]),
            sizes: Some(vec!["gb-1-5".to_string()]),
            favorites: Some(true),
            sort: Some(LibrarySort::TitleAsc),
            sort_reversed: Some(true),
            ..Default::default()
        });
        UI_STORE.open_modal(Modal::Detail {
            game_id: "hades".to_string(),
        });
        UI_STORE.show_in_library(
            LibraryFiltersPatch {
                tags: Some(vec!["roguelike".to_string()]),
                sort: Some(LibrarySort::TitleAsc),
                sort_reversed: Some(true),
                ..Default::default()
            },
            Some("hades"),
            LIBRARY_ALL_TAB,
        );
        let after = UI_STORE.get_state();
        assert!(after.modals.is_empty());
        assert_eq!(
            after.library,
            LibraryFilters {
                tab: LIBRARY_ALL_TAB.to_string(),
                tags: vec!["roguelike".to_string()],
                sort: LibrarySort::TitleAsc,
                sort_reversed: true,
                ..Default::default()
            }
        );
        assert_eq!(
            after.library_focus.get(LIBRARY_ALL_TAB).map(String::as_str),
            Some("hades")
        );
        let request = after.library_focus_request.as_ref().expect("a request");
        assert_eq!(request.game_id, "hades");
        UI_STORE.clear_library_focus_request();
        assert_eq!(UI_STORE.get_state().library_focus_request, None);
    });
}

// describe('SETTINGS_SECTIONS')

#[test]
fn lists_recompilations_between_emulators_and_vr() {
    let at = section_at(SettingsSection::Recompilations);
    assert_eq!(SETTINGS_SECTIONS[at - 1], SettingsSection::Emulators);
    assert_eq!(SETTINGS_SECTIONS[at + 1], SettingsSection::Vr);
}

#[test]
fn lists_vr_directly_beneath_recompilations_before_convert() {
    let at = section_at(SettingsSection::Vr);
    assert_eq!(SETTINGS_SECTIONS[at - 1], SettingsSection::Recompilations);
    assert_eq!(SETTINGS_SECTIONS[at + 1], SettingsSection::Convert);
}

#[test]
fn opens_one_recompilation_page_per_game() {
    ui_test(async {
        let first = UI_STORE.open_modal(recomp("rom:mk64", None));
        assert_eq!(
            UI_STORE.open_modal(recomp("rom:mk64", Some(RecompFocus::Files))),
            first
        );
        assert_ne!(UI_STORE.open_modal(recomp("rom:sm64", None)), first);
    });
}

#[test]
fn lists_convert_between_vr_and_streaming_and_streaming_before_metadata() {
    let at = section_at(SettingsSection::Convert);
    assert_eq!(SETTINGS_SECTIONS[at - 1], SettingsSection::Vr);
    assert_eq!(SETTINGS_SECTIONS[at + 1], SettingsSection::Streaming);
    assert_eq!(SETTINGS_SECTIONS[at + 2], SettingsSection::Metadata);
}

#[test]
fn opens_the_streaming_section_from_a_settings_modal_request() {
    ui_test(async {
        show_tab(LIBRARY_SETTINGS_TAB);
        UI_STORE.open_modal(settings(Some("streaming")));
        let (section, _) = tab_request().expect("a request");
        assert_eq!(section.as_deref(), Some("streaming"));
    });
}

// describe('event toasts held until the parked notices arrive')

#[test]
fn drops_the_held_ones_when_main_kept_notices_they_are_among_them_and_shows_later_ones_at_once() {
    ui_test(async {
        hold_event_toasts(None);
        show_event_toast(event_toast("played"));
        let dialog = Rc::new(Cell::new(false));
        show_for_notice_event({
            let dialog = dialog.clone();
            move || dialog.set(true)
        });
        assert!(texts().is_empty());
        release_event_toasts(false);
        assert!(texts().is_empty());
        assert!(!dialog.get());
        show_event_toast(event_toast("installed"));
        assert_eq!(texts(), ["installed"]);
    });
}

#[test]
fn shows_the_held_ones_when_main_kept_none_not_a_return_from_parking_once() {
    ui_test(async {
        hold_event_toasts(None);
        show_event_toast(event_toast("a"));
        show_event_toast(None);
        release_event_toasts(true);
        release_event_toasts(true);
        assert_eq!(texts(), ["a"]);
    });
}

#[test]
fn shows_them_after_the_longest_wait_when_the_notices_never_arrive() {
    ui_test(async {
        hold_event_toasts(Some(1_000));
        show_event_toast(event_toast("late"));
        assert!(texts().is_empty());
        advance(1_000).await;
        assert_eq!(texts(), ["late"]);
    });
}
