//! The tests of input/stickScrollX.test.ts: `dispatchStickX` (the right stick held left / right).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::actions::{pop_layer, push_layer, reset_action_bus, ROOT_LAYER};
use super::stick_scroll_x::{dispatch_stick_x, register_stick_x};

#[test]
fn reaches_the_scroller_on_the_top_layer_only_a_modal_over_the_library_takes_the_stick() {
    let library = Rc::new(RefCell::new(Vec::new()));
    let off = {
        let library = library.clone();
        register_stick_x(ROOT_LAYER, move |deflection, ms| {
            library.borrow_mut().push((deflection, ms));
            true
        })
    };
    assert!(dispatch_stick_x(0.5, 16.0));
    assert_eq!(*library.borrow(), [(0.5, 16.0)]);

    push_layer("modal", None);
    assert!(!dispatch_stick_x(0.5, 16.0));
    assert_eq!(library.borrow().len(), 1);
    pop_layer("modal");
    assert!(dispatch_stick_x(-1.0, 16.0));
    assert_eq!(library.borrow().len(), 2);
    off();
    reset_action_bus();
}

#[test]
fn asks_the_latest_registration_first_and_goes_on_when_one_passes_nothing_to_scroll() {
    let older = Rc::new(Cell::new(0));
    let newer = Rc::new(Cell::new(0));
    let off_older = {
        let older = older.clone();
        register_stick_x(ROOT_LAYER, move |_, _| {
            older.set(older.get() + 1);
            true
        })
    };
    let off_newer = {
        let newer = newer.clone();
        register_stick_x(ROOT_LAYER, move |_, _| {
            newer.set(newer.get() + 1);
            false
        })
    };
    assert!(dispatch_stick_x(1.0, 16.0));
    assert_eq!(newer.get(), 1);
    assert_eq!(older.get(), 1);
    off_older();
    off_newer();
    reset_action_bus();
}

#[test]
fn does_nothing_once_unregistered() {
    let called = Rc::new(Cell::new(false));
    let off = {
        let called = called.clone();
        register_stick_x(ROOT_LAYER, move |_, _| {
            called.set(true);
            true
        })
    };
    off();
    assert!(!dispatch_stick_x(1.0, 16.0));
    assert!(!called.get());
    reset_action_bus();
}
