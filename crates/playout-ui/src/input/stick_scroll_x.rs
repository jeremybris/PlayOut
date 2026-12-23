//! The right stick's left / right, held: what scrolls sideways while it is held (the Library's tab strip when its tabs
//! do not fit). `gamepad.rs` calls [`dispatch_stick_x`] on every frame the stick is held left or right, with the
//! deflection past the dead zone and the time since the last frame. Only the handlers on the top action layer are
//! asked (a modal over the Library takes the stick away from its tabs); the latest registration first, and a handler
//! returns false to pass (its strip fits, so there is nothing to scroll).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::actions::top_layer;
use crate::react::Unsubscribe;
use crate::window_local::WindowLocal;

/// `deflection` -1 (left) .. 1 (right), past the dead zone; `ms` since the last call. Return true when it scrolled.
pub type StickXHandler = Rc<dyn Fn(f64, f64) -> bool>;

#[derive(Clone)]
struct Entry {
    id: u64,
    layer: String,
    handler: StickXHandler,
}

static HANDLERS: WindowLocal<RefCell<Vec<Entry>>> = WindowLocal::new(|| RefCell::new(Vec::new()));
static NEXT_ID: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(1));

/// Register a sideways scroller on `layer`; returns the unregister function.
pub fn register_stick_x(layer: &str, handler: impl Fn(f64, f64) -> bool + 'static) -> Unsubscribe {
    let id = NEXT_ID.get();
    NEXT_ID.set(id + 1);
    let entry = Entry {
        id,
        layer: layer.to_string(),
        handler: Rc::new(handler),
    };
    HANDLERS.with_mut(|handlers| handlers.push(entry));
    Box::new(move || {
        // Dropped after the borrow has ended (the handler owns what its closure captured).
        let _removed = HANDLERS.with_mut(|handlers| {
            let index = handlers.iter().position(|entry| entry.id == id)?;
            Some(handlers.remove(index))
        });
    })
}

/// Offer one frame of a held right stick left / right; returns whether something scrolled.
pub fn dispatch_stick_x(deflection: f64, ms: f64) -> bool {
    let top = top_layer();
    let count = HANDLERS.with_ref(Vec::len);
    for index in (0..count).rev() {
        // Copied out at each step: a handler may register or unregister handlers.
        let entry = HANDLERS.with_ref(|handlers| handlers.get(index).cloned());
        let Some(entry) = entry.filter(|entry| entry.layer == top) else {
            continue;
        };
        if (entry.handler)(deflection, ms) {
            return true;
        }
    }
    false
}
