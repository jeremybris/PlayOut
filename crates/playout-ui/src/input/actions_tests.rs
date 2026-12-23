//! The tests of input/actions.test.ts. The focus engine's calls are replaced, as the original mocked `./focus`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::actions::*;
use super::focus::FocusDetails;

#[derive(Default)]
struct FocusMock {
    navigated: RefCell<Vec<(Direction, FocusDetails)>>,
    arrows: RefCell<Vec<Direction>>,
    enters: Cell<u32>,
    /// `pressArrow.mockReturnValueOnce(true)`.
    take_next_arrow: Cell<bool>,
}

impl FocusCalls for FocusMock {
    fn navigate_by_direction(&self, direction: Direction, details: FocusDetails) {
        self.navigated.borrow_mut().push((direction, details));
    }
    fn press_arrow(&self, direction: Direction) -> bool {
        self.arrows.borrow_mut().push(direction);
        self.take_next_arrow.replace(false)
    }
    fn press_enter(&self) {
        self.enters.set(self.enters.get() + 1);
    }
}

/// `beforeEach`: a fresh bus and fresh mocks.
fn set_up() -> Rc<FocusMock> {
    reset_action_bus();
    let mock = Rc::new(FocusMock::default());
    FOCUS_CALLS.set(mock.clone());
    mock
}

/// A handler that counts its calls and answers `takes`.
fn counting(takes: bool) -> (Rc<Cell<u32>>, ActionHandler) {
    let calls = Rc::new(Cell::new(0));
    let handler: ActionHandler = {
        let calls = calls.clone();
        Rc::new(move |_action, _source| {
            calls.set(calls.get() + 1);
            takes
        })
    };
    (calls, handler)
}

fn on(action: ButtonAction, handler: ActionHandler) -> ActionHandlers {
    ActionHandlers::from([(action, handler)])
}

// describe('action bus')

#[test]
fn routes_directions_to_the_focused_element_first_then_to_the_focus_engine() {
    let focus = set_up();
    assert!(dispatch_action(Action::Left, ActionSource::Keyboard));
    assert_eq!(*focus.arrows.borrow(), [Direction::Left]);
    assert_eq!(
        *focus.navigated.borrow(),
        [(Direction::Left, FocusDetails::source("keyboard"))]
    );

    focus.take_next_arrow.set(true);
    dispatch_action(Action::Right, ActionSource::Gamepad);
    assert_eq!(focus.navigated.borrow().len(), 1);
}

#[test]
fn routes_accept_to_the_focused_element() {
    let focus = set_up();
    assert!(dispatch_action(Action::Accept, ActionSource::Gamepad));
    assert_eq!(focus.enters.get(), 1);
}

#[test]
fn delivers_button_actions_to_the_top_layer_only_newest_registration_first() {
    set_up();
    let (root, root_handler) = counting(true);
    let (modal, modal_handler) = counting(true);
    let _ = register_action_handlers(ROOT_LAYER, on(ButtonAction::Back, root_handler));
    assert!(dispatch_action(Action::Back, ActionSource::Gamepad));
    assert_eq!(root.get(), 1);

    push_layer("modal", None);
    assert_eq!(top_layer(), "modal");
    assert!(!dispatch_action(Action::Back, ActionSource::Gamepad));
    let _ = register_action_handlers("modal", on(ButtonAction::Back, modal_handler));
    dispatch_action(Action::Back, ActionSource::Gamepad);
    assert_eq!(modal.get(), 1);
    assert_eq!(root.get(), 1);

    pop_layer("modal");
    dispatch_action(Action::Back, ActionSource::Gamepad);
    assert_eq!(root.get(), 2);
}

#[test]
fn lets_a_handler_decline_so_an_earlier_registration_gets_the_action() {
    set_up();
    let (first, first_handler) = counting(true);
    let (second, second_handler) = counting(false);
    let _ = register_action_handlers(ROOT_LAYER, on(ButtonAction::X, first_handler));
    let off = register_action_handlers(ROOT_LAYER, on(ButtonAction::X, second_handler));
    dispatch_action(Action::X, ActionSource::Keyboard);
    assert_eq!(second.get(), 1);
    assert_eq!(first.get(), 1);
    off();
    dispatch_action(Action::X, ActionSource::Keyboard);
    assert_eq!(second.get(), 1);
    assert_eq!(first.get(), 2);
}

#[test]
fn never_removes_the_root_layer() {
    set_up();
    pop_layer(ROOT_LAYER);
    assert_eq!(top_layer(), ROOT_LAYER);
}

#[test]
fn remembers_the_container_focus_key_of_each_layer_for_the_top_layer_only() {
    set_up();
    assert_eq!(top_layer_focus_key(), None);
    push_layer("search", Some("search"));
    push_layer("detail", Some("detail"));
    assert_eq!(top_layer_focus_key().as_deref(), Some("detail"));
    // The detail panel closes: the sheet underneath is the fallback for a vanished restore target.
    pop_layer("detail");
    assert_eq!(top_layer(), "search");
    assert_eq!(top_layer_focus_key().as_deref(), Some("search"));
    pop_layer("search");
    assert_eq!(top_layer_focus_key(), None);
    // A layer pushed without a key has none, and the key goes away with the layer.
    push_layer("osk", None);
    assert_eq!(top_layer_focus_key(), None);
    push_layer("detail", Some("detail"));
    reset_action_bus();
    assert_eq!(top_layer_focus_key(), None);
}

// describe('action bus: frozen input and layer order')

#[test]
fn drops_directions_and_accept_while_frozen_and_lets_buttons_through() {
    let focus = set_up();
    let (back, back_handler) = counting(true);
    let _ = register_action_handlers(ROOT_LAYER, on(ButtonAction::Back, back_handler));
    set_input_frozen(true);
    assert!(is_input_frozen());
    assert!(!dispatch_action(Action::Accept, ActionSource::Gamepad));
    assert_eq!(focus.enters.get(), 0);
    assert!(!dispatch_action(Action::Down, ActionSource::Gamepad));
    assert!(focus.arrows.borrow().is_empty());
    assert!(focus.navigated.borrow().is_empty());
    assert!(dispatch_action(Action::Back, ActionSource::Gamepad));
    assert_eq!(back.get(), 1);

    set_input_frozen(false);
    assert!(dispatch_action(Action::Accept, ActionSource::Gamepad));
    assert_eq!(focus.enters.get(), 1);
    assert!(dispatch_action(Action::Down, ActionSource::Gamepad));
    assert_eq!(focus.navigated.borrow().len(), 1);
}

#[test]
fn tells_listeners_about_dropped_actions_and_resets_the_freeze_with_the_bus() {
    set_up();
    let seen = Rc::new(RefCell::new(Vec::new()));
    {
        let seen = seen.clone();
        let _off = add_action_listener(move |action, source, handled| {
            seen.borrow_mut().push((action, source, handled))
        });
    }
    set_input_frozen(true);
    dispatch_action(Action::Left, ActionSource::Keyboard);
    assert_eq!(
        *seen.borrow(),
        [(Action::Left, ActionSource::Keyboard, false)]
    );
    reset_action_bus();
    assert!(!is_input_frozen());
}

/// Not in the original: its listeners were a `Set`, iterated live.
#[test]
fn a_listener_removed_by_an_earlier_one_is_not_called_and_one_added_meanwhile_is() {
    set_up();
    let calls = Rc::new(RefCell::new(Vec::new()));
    let off_second: Rc<RefCell<Option<crate::react::Unsubscribe>>> = Rc::default();
    let _first = {
        let (calls, off_second) = (calls.clone(), off_second.clone());
        add_action_listener(move |_, _, _| {
            calls.borrow_mut().push("first");
            if let Some(off) = off_second.take() {
                off();
                let calls = calls.clone();
                let _third = add_action_listener(move |_, _, _| calls.borrow_mut().push("third"));
            }
        })
    };
    let off = {
        let calls = calls.clone();
        add_action_listener(move |_, _, _| calls.borrow_mut().push("second"))
    };
    *off_second.borrow_mut() = Some(off);
    dispatch_action(Action::X, ActionSource::Program);
    assert_eq!(*calls.borrow(), ["first", "third"]);
    reset_action_bus();
}

#[test]
fn orders_layers_by_their_push_with_the_root_and_unknown_layers_at_0() {
    set_up();
    assert_eq!(layer_order(ROOT_LAYER), 0);
    assert_eq!(layer_order("nope"), 0);
    push_layer("a", None);
    push_layer("b", None);
    assert!(layer_order("b") > layer_order("a"));
    assert!(layer_order("a") > 0);
    // Re-pushing moves a layer to the top and makes it the newest.
    push_layer("a", None);
    assert_eq!(top_layer(), "a");
    assert!(layer_order("a") > layer_order("b"));
    pop_layer("a");
    assert_eq!(layer_order("a"), 0);
}
