//! Typed in-memory event bus for the mock API. Mirrors the renderer-facing half of the core's events.rs: listeners
//! are isolated from each other (one failing listener never blocks the rest) and `on` returns an unsubscribe
//! function.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{EventListener, Unsubscribe};
use playout_shared::panics::catch_panic;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use tracing::error;

/// TS `(payload: PlayOutEvents[E]) => void`: it gets the event, whose variant carries the payload.
pub type MockListener = EventListener;

#[derive(Default)]
struct Listeners {
    next_id: u64,
    /// Per event, the listeners in the order they subscribed (a JS Set iterates in insertion order).
    by_event: HashMap<PlayOutEventName, Vec<(u64, MockListener)>>,
    /// Listeners for every event (see [`MockEmitter::on_any`]).
    any: Vec<(u64, MockListener)>,
}

/// The mock's event bus. Cloning gives another handle on the same bus (TS passed the one object around).
#[derive(Clone, Default)]
pub struct MockEmitter {
    listeners: Arc<Mutex<Listeners>>,
}

pub fn create_emitter() -> MockEmitter {
    MockEmitter::default()
}

impl std::fmt::Debug for MockEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockEmitter").finish_non_exhaustive()
    }
}

/// What a panic carried, as text (the `err` of the TS `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "unknown panic"
    }
}

impl MockEmitter {
    /// TS `emit(event, payload)`: the event name is the variant. Takes the event by value or by reference.
    pub fn emit(&self, event: impl Borrow<PlayOutEvent>) {
        let event: &PlayOutEvent = event.borrow();
        let name = event.name();
        // Copied out of the lock, so a listener that unsubscribes, subscribes or emits during dispatch cannot
        // disturb the iteration.
        let listeners: Vec<MockListener> = {
            let inner = self.listeners.lock();
            inner
                .by_event
                .get(&name)
                .into_iter()
                .flatten()
                .chain(inner.any.iter())
                .map(|(_, listener)| Arc::clone(listener))
                .collect()
        };
        for listener in listeners {
            if let Err(panic) = catch_panic(|| listener(event)) {
                error!(
                    "[mock] listener for {name} failed: {}",
                    panic_text(panic.as_ref())
                );
            }
        }
    }

    /// Call `listener` on every emit of `event`; the returned function removes it (calling it twice is harmless).
    // PORT-NOTE: subscribing the same function twice counted once in TS (a Set). Rust closures have no identity, so
    // each subscription is its own; the mock never subscribed one twice.
    pub fn on(
        &self,
        event: PlayOutEventName,
        listener: impl Fn(&PlayOutEvent) + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = {
            let mut inner = self.listeners.lock();
            inner.next_id += 1;
            let id = inner.next_id;
            inner
                .by_event
                .entry(event)
                .or_default()
                .push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.listeners);
        Box::new(move || {
            if let Some(listeners) = weak.upgrade() {
                if let Some(list) = listeners.lock().by_event.get_mut(&event) {
                    list.retain(|(other, _)| *other != id);
                }
            }
        })
    }

    /// Call `listener` on every emit of every event, after the event's own listeners.
    // PORT-NOTE: added (no TS counterpart). `PlayOutApi::on` takes one listener for all events, so the mock API
    // subscribes it here.
    pub fn on_any(&self, listener: MockListener) -> Unsubscribe {
        let id = {
            let mut inner = self.listeners.lock();
            inner.next_id += 1;
            let id = inner.next_id;
            inner.any.push((id, listener));
            id
        };
        let weak = Arc::downgrade(&self.listeners);
        Box::new(move || {
            if let Some(listeners) = weak.upgrade() {
                listeners.lock().any.retain(|(other, _)| *other != id);
            }
        })
    }

    /// How many listeners hear `event`, those of [`MockEmitter::on_any`] included.
    pub fn listener_count(&self, event: PlayOutEventName) -> usize {
        let inner = self.listeners.lock();
        inner.by_event.get(&event).map_or(0, Vec::len) + inner.any.len()
    }
}

// PORT-NOTE: emitter.ts has no test file; these check the contract its comments state.
#[cfg(test)]
mod tests {
    use super::*;
    use playout_shared::types::WindowFocusPayload;

    fn focus(focused: bool) -> PlayOutEvent {
        PlayOutEvent::WindowFocus(WindowFocusPayload { focused })
    }

    #[test]
    fn a_failing_listener_does_not_block_the_rest() {
        let emitter = create_emitter();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _bad = emitter.on(PlayOutEventName::WindowFocus, |_| panic!("bad listener"));
        let log = Arc::clone(&seen);
        let _good = emitter.on(PlayOutEventName::WindowFocus, move |event| {
            log.lock().push(event.clone())
        });
        let _other = emitter.on(PlayOutEventName::LibraryChanged, |_| {
            panic!("another event")
        });
        emitter.emit(focus(true));
        emitter.emit(&focus(false));
        assert_eq!(*seen.lock(), [focus(true), focus(false)]);
    }

    #[test]
    fn a_listener_may_unsubscribe_during_dispatch() {
        let emitter = create_emitter();
        let off = Arc::new(Mutex::new(None::<Unsubscribe>));
        let count = Arc::new(Mutex::new(0));
        let first = {
            let off = Arc::clone(&off);
            emitter.on(PlayOutEventName::WindowFocus, move |_| {
                let off = off.lock().take();
                if let Some(off) = off {
                    off();
                }
            })
        };
        let second = {
            let count = Arc::clone(&count);
            emitter.on(PlayOutEventName::WindowFocus, move |_| *count.lock() += 1)
        };
        *off.lock() = Some(second);
        emitter.emit(focus(true)); // the round it was removed in still reaches it
        emitter.emit(focus(true));
        assert_eq!(*count.lock(), 1);
        assert_eq!(emitter.listener_count(PlayOutEventName::WindowFocus), 1);
        first();
        assert_eq!(emitter.listener_count(PlayOutEventName::WindowFocus), 0);
    }

    #[test]
    fn a_listener_for_every_event_counts_for_each() {
        let emitter = create_emitter();
        let count = Arc::new(Mutex::new(0));
        let log = Arc::clone(&count);
        let off = emitter.on_any(Arc::new(move |_: &PlayOutEvent| *log.lock() += 1));
        emitter.emit(focus(true));
        assert_eq!(*count.lock(), 1);
        assert_eq!(emitter.listener_count(PlayOutEventName::SystemStatus), 1);
        off();
        emitter.emit(focus(true));
        assert_eq!(*count.lock(), 1);
    }
}
