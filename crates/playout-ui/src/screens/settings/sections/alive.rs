//! Not a port of a TypeScript file: the guard the scans, pickers and checks of the settings sections need, whose
//! promises outlived their component. React ignored a `setState` after the unmount; a Dioxus signal or `EventHandler`
//! of an unmounted component is gone, and using it panics. (What `components/alive.rs` is for the components.)

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::react::use_unmount;

/// Whether the component that made it (with [`use_alive`]) is mounted.
#[derive(Clone)]
pub(super) struct Alive(Rc<Cell<bool>>);

impl Alive {
    pub(super) fn get(&self) -> bool {
        self.0.get()
    }

    /// `setState(value)`: nothing once the component is gone.
    pub(super) fn set<T: 'static>(&self, mut signal: Signal<T>, value: T) {
        if self.get() {
            signal.set(value);
        }
    }

    /// `setState((prev) => next)`: nothing once the component is gone.
    pub(super) fn update<T: 'static>(&self, mut signal: Signal<T>, change: impl FnOnce(&mut T)) {
        if self.get() {
            signal.with_mut(change);
        }
    }
}

pub(super) fn use_alive() -> Alive {
    let alive = use_hook(|| Alive(Rc::new(Cell::new(true))));
    use_unmount({
        let alive = alive.clone();
        move || alive.0.set(false)
    });
    alive
}
