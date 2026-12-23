//! Not a port of a TypeScript file: the guard the ported components need where a promise of the original outlived
//! its component. React ignored a `setState` or a prop call after the unmount; a Dioxus signal or `EventHandler` of
//! an unmounted component is gone, and using it panics.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::react::use_unmount;

/// `true` while the calling component is mounted. A detached task asks it, after every `.await`, before it touches the
/// component's signals and handlers.
pub(super) fn use_alive() -> Rc<Cell<bool>> {
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let alive = alive.clone();
        move || alive.set(false)
    });
    alive
}
