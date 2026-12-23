//! The tests of input/keyboard.test.ts.

use serde_json::json;

use super::actions::Action;
use super::focus::Direction;
use super::keyboard::{
    action_for_key, editable_leave_direction, editable_selector, is_editable,
    on_window_blur_release_text,
};
use crate::dom::{DomEvent, DomTarget};
use crate::testing::ui_test;

fn key(key: &str) -> DomEvent {
    DomEvent {
        key: key.to_string(),
        ..DomEvent::default()
    }
}

fn ctrl(name: &str) -> DomEvent {
    DomEvent {
        ctrl_key: true,
        ..key(name)
    }
}

// describe('editableLeaveDirection')

#[test]
fn hands_arrow_up_arrow_down_inside_a_text_input_to_the_focus_engine() {
    assert_eq!(
        editable_leave_direction(&key("ArrowDown")),
        Some(Direction::Down)
    );
    assert_eq!(
        editable_leave_direction(&key("ArrowUp")),
        Some(Direction::Up)
    );
}

#[test]
fn leaves_horizontal_arrows_typing_and_backspace_with_the_input() {
    for name in ["ArrowLeft", "ArrowRight", "a", "Backspace", "Escape"] {
        assert_eq!(editable_leave_direction(&key(name)), None, "{name}");
    }
}

#[test]
fn ignores_modified_arrows_editor_shortcuts_stay_with_the_input() {
    assert_eq!(editable_leave_direction(&ctrl("ArrowDown")), None);
    let alt = DomEvent {
        alt_key: true,
        ..key("ArrowUp")
    };
    assert_eq!(editable_leave_direction(&alt), None);
    let meta = DomEvent {
        meta_key: true,
        ..key("ArrowUp")
    };
    assert_eq!(editable_leave_direction(&meta), None);
}

// describe('actionForKey')

#[test]
fn maps_the_search_keys_to_view_select_the_options_key_to_y_and_ctrl_arrows_to_section_jumps() {
    assert_eq!(action_for_key(&key("/")), Some(Action::Select));
    assert_eq!(action_for_key(&key("F3")), Some(Action::Select));
    assert_eq!(action_for_key(&key("F1")), Some(Action::Select));
    assert_eq!(action_for_key(&ctrl("f")), Some(Action::Select));
    assert_eq!(action_for_key(&key("f")), Some(Action::X));
    assert_eq!(action_for_key(&key("ContextMenu")), Some(Action::Y));
    assert_eq!(action_for_key(&key("F10")), Some(Action::Start));
    assert_eq!(action_for_key(&ctrl("ArrowUp")), Some(Action::SectionPrev));
    assert_eq!(
        action_for_key(&ctrl("ArrowDown")),
        Some(Action::SectionNext)
    );
    assert_eq!(action_for_key(&key("ArrowDown")), Some(Action::Down));
    assert_eq!(action_for_key(&ctrl("ArrowLeft")), None);
    assert_eq!(action_for_key(&key("PageUp")), Some(Action::Lt));
    assert_eq!(action_for_key(&key("PageDown")), Some(Action::Rt));
}

// describe('onWindowBlurReleaseText')

/// The original watched `blur()` on fake elements. The element is only known to the page here, so this checks what
/// decides: which targets count as text, and that the selector given to the page names the same ones.
#[test]
fn lets_go_of_a_text_field_when_the_window_loses_the_focus_and_leaves_other_controls_alone() {
    let input = |kind: &str| -> DomTarget {
        serde_json::from_value(json!({ "tag": "input", "inputType": kind })).unwrap()
    };
    assert!(is_editable(&input("text")));
    assert!(!is_editable(&input("range")));
    assert!(!is_editable(&DomTarget::default()));

    let selector = editable_selector();
    assert!(selector.starts_with("input:not("));
    assert!(selector.contains(", textarea"));
    for kind in [
        "text", "search", "password", "range", "checkbox", "button", "color",
    ] {
        let excluded = selector.contains(&format!(":not([type=\"{kind}\" i])"));
        assert_eq!(excluded, !is_editable(&input(kind)), "{kind}");
    }
    // Nothing focused (no page at all): harmless.
    ui_test(async { on_window_blur_release_text() });
}
