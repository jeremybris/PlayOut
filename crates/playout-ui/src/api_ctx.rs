//! The API of this window: what `window.playout` (and `import { api } from './api/client'`) was.
//!
//! ```ignore
//! // TS:  const settings = await api.getSettings()
//! let settings = api().get_settings().await?;
//!
//! // TS:  const off = api.on('library:changed', ({ gameIds }) => { ... });  ...  off()
//! let off = api_ctx::on(PlayOutEventName::LibraryChanged, move |event| {
//!     let PlayOutEvent::LibraryChanged(payload) = event else { return };
//!     ...
//! });
//! ...
//! off();
//!
//! // TS, in a component:  useEffect(() => api.on('overlay:state', (s) => setOpen(s.open)), [])
//! use_api_event(PlayOutEventName::OverlayState, move |event| {
//!     if let PlayOutEvent::OverlayState(state) = event { open.set(state.open) }
//! });
//! ```
//!
//! `crate::api::client::api` (the port of `api/client.ts`) is this module's [`api`]; code ported from a file that
//! imported `api` from `api/client` keeps importing it from there.
//!
//! **Listeners run on the window's thread.** The core emits events from any thread; a listener registered here is
//! called inside this window's Dioxus runtime, one event after the other in the order they were emitted, so it may
//! touch stores, signals and window-locals. An event emitted on the window's own thread while that window is
//! current (the in-memory mock API, a test) is delivered at once, before `emit` returns, as the mock of the
//! original did; every other one arrives as its own task, as an IPC message did.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::ThreadId;

use dioxus::core::{use_drop, use_hook};
use futures::channel::mpsc;
use futures::StreamExt;
use playout_shared::api::{EventListener, PlayOutApi, Unsubscribe as ApiUnsubscribe};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use crate::react::Unsubscribe;
use crate::rt;
use crate::window_local::{current_registry, WindowLocal};

type EventCallback = Rc<dyn Fn(&PlayOutEvent)>;

struct ListenerEntry {
    id: u64,
    /// `None`: every event.
    events: Option<Vec<PlayOutEventName>>,
    callback: EventCallback,
}

#[derive(Default)]
struct ApiSlot {
    api: RefCell<Option<Arc<dyn PlayOutApi>>>,
    /// Stops the one subscription this window holds on the API (all its listeners hang off it).
    stop_source: RefCell<Option<ApiUnsubscribe>>,
    listeners: RefCell<Vec<ListenerEntry>>,
    next_listener: Cell<u64>,
}

static SLOT: WindowLocal<ApiSlot> = WindowLocal::new(ApiSlot::default);

fn dispatch(slot: &ApiSlot, event: &PlayOutEvent) {
    let name = event.name();
    // Copied first: a listener may subscribe or unsubscribe while it runs.
    let callbacks: Vec<EventCallback> = slot
        .listeners
        .borrow()
        .iter()
        .filter(|entry| entry.events.as_ref().is_none_or(|events| events.contains(&name)))
        .map(|entry| entry.callback.clone())
        .collect();
    for callback in callbacks {
        callback(event);
    }
}

/// Which window a subscription belongs to, in a form a `Send + Sync` listener can carry: the thread it was made on
/// and the address of that window's registry.
#[derive(Clone, Copy)]
struct Home {
    thread: ThreadId,
    registry: usize,
}

impl Home {
    fn here() -> Self {
        Self {
            thread: std::thread::current().id(),
            registry: Rc::as_ptr(&current_registry()) as usize,
        }
    }

    /// Whether the caller is on the home thread with the home window current.
    fn is_current(&self) -> bool {
        std::thread::current().id() == self.thread
            && Rc::as_ptr(&current_registry()) as usize == self.registry
    }
}

/// Give this window its API. `boot` calls it before the first render; a test calls it with its mock. Calling it
/// again replaces the API (the listeners registered with [`on`] stay and follow the new one).
pub fn provide_api(api: Arc<dyn PlayOutApi>) {
    let source = api.clone();
    attach_event_source(move |listener| source.on(listener));
    SLOT.with(|slot| *slot.api.borrow_mut() = Some(api));
}

/// Make `subscribe` the one source of this window's events (what [`provide_api`] does with `api.on`).
fn attach_event_source(subscribe: impl FnOnce(EventListener) -> ApiUnsubscribe) {
    let slot = SLOT.handle();
    if let Some(stop) = slot.stop_source.borrow_mut().take() {
        stop();
    }
    let home = Home::here();
    // Events from other threads (the core's workers) cross over through this queue.
    let (sender, mut receiver) = mpsc::unbounded::<PlayOutEvent>();
    let queue = rt::has_runtime().then_some(sender);
    if queue.is_some() {
        let weak = Rc::downgrade(&slot);
        rt::spawn_detached(async move {
            while let Some(event) = receiver.next().await {
                let Some(slot) = weak.upgrade() else { break };
                dispatch(&slot, &event);
            }
        });
    }
    let stop = subscribe(Arc::new(move |event: &PlayOutEvent| {
        if home.is_current() {
            // Same thread, same window: deliver now (the mock's and the tests' synchronous emit).
            SLOT.with(|slot| dispatch(slot, event));
        } else if let Some(queue) = &queue {
            let _ = queue.unbounded_send(event.clone());
        }
        // No runtime to deliver in (a plain unit test emitting from another thread): dropped.
    }));
    *slot.stop_source.borrow_mut() = Some(stop);
}

/// The API of this window, or `None` before [`provide_api`].
pub fn try_api() -> Option<Arc<dyn PlayOutApi>> {
    SLOT.with(|slot| slot.api.borrow().clone())
}

/// The API of this window: `api().get_settings().await`. Usable anywhere on the window's thread (components,
/// stores, input code).
///
/// Panics when the window has none: `boot::use_boot` gives every window one; a test calls [`provide_api`] first.
pub fn api() -> Arc<dyn PlayOutApi> {
    try_api().unwrap_or_else(|| {
        panic!(
            "playout_ui::api_ctx::api(): this window has no API yet. boot::use_boot() provides it in the app; in a \
             test call api_ctx::provide_api(mock) first."
        )
    })
}

/// The API, as a hook (the same value as [`api`], fetched once per component).
pub fn use_api() -> Arc<dyn PlayOutApi> {
    use_hook(api)
}

fn add_listener(events: Option<Vec<PlayOutEventName>>, callback: EventCallback) -> Unsubscribe {
    let slot = SLOT.handle();
    let id = slot.next_listener.get() + 1;
    slot.next_listener.set(id);
    slot.listeners.borrow_mut().push(ListenerEntry {
        id,
        events,
        callback,
    });
    let weak = Rc::downgrade(&slot);
    Box::new(move || {
        if let Some(slot) = weak.upgrade() {
            slot.listeners.borrow_mut().retain(|entry| entry.id != id);
        }
    })
}

/// `api.on(event, listener)`: call `listener` for every `event` until the returned function is called. The
/// listener gets the whole [`PlayOutEvent`]; take the payload out with `let PlayOutEvent::X(payload) = event else
/// { return };`.
///
/// May be called before [`provide_api`] (a state module's `init()`): the listener starts hearing events once the
/// window has its API.
pub fn on(event: PlayOutEventName, listener: impl Fn(&PlayOutEvent) + 'static) -> Unsubscribe {
    add_listener(Some(vec![event]), Rc::new(listener))
}

/// One listener for several events.
pub fn on_events(
    events: &[PlayOutEventName],
    listener: impl Fn(&PlayOutEvent) + 'static,
) -> Unsubscribe {
    add_listener(Some(events.to_vec()), Rc::new(listener))
}

/// One listener for every event.
pub fn on_any(listener: impl Fn(&PlayOutEvent) + 'static) -> Unsubscribe {
    add_listener(None, Rc::new(listener))
}

fn use_listener(events: Option<Vec<PlayOutEventName>>, handler: impl FnMut(&PlayOutEvent) + 'static) {
    // The newest closure is the one called, so it may capture this render's props and state.
    let latest: Rc<RefCell<Box<dyn FnMut(&PlayOutEvent)>>> = {
        let mut handler = Some(Box::new(handler) as Box<dyn FnMut(&PlayOutEvent)>);
        let latest = use_hook(|| Rc::new(RefCell::new(handler.take().expect("first render"))));
        if let Some(handler) = handler {
            *latest.borrow_mut() = handler;
        }
        latest
    };
    let stop = use_hook(|| {
        let stop = add_listener(
            events,
            Rc::new(move |event: &PlayOutEvent| {
                // An event raised from inside the handler (a synchronous mock) is not delivered into itself.
                if let Ok(mut handler) = latest.try_borrow_mut() {
                    handler(event);
                }
            }),
        );
        Rc::new(RefCell::new(Some(stop)))
    });
    use_drop(move || {
        if let Some(stop) = stop.borrow_mut().take() {
            stop();
        }
    });
}

/// Subscribe a component to one event for as long as it is mounted:
/// `useEffect(() => api.on(event, handler), [])`. The subscription is made during the first render (no event
/// between render and effect is lost) and removed when the component unmounts.
pub fn use_api_event(event: PlayOutEventName, handler: impl FnMut(&PlayOutEvent) + 'static) {
    use_listener(Some(vec![event]), handler);
}

/// [`use_api_event`] for several events.
pub fn use_api_events(events: &[PlayOutEventName], handler: impl FnMut(&PlayOutEvent) + 'static) {
    use_listener(Some(events.to_vec()), handler);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{settle, ui_test, ui_test_with_root};
    use dioxus::prelude::*;
    use playout_shared::api::EventHub;
    use playout_shared::types::{PlayOutEvent, PlayOutEventName};

    fn library_changed() -> PlayOutEvent {
        PlayOutEvent::from_payload_json(
            PlayOutEventName::RecompChanged,
            serde_json::json!({ "ids": ["a"] }),
        )
        .expect("a recomp:changed payload")
    }

    fn other_event() -> PlayOutEvent {
        PlayOutEvent::from_payload_json(
            PlayOutEventName::WindowFocus,
            serde_json::json!({ "focused": true }),
        )
        .expect("a window:focus payload")
    }

    #[test]
    fn a_listener_hears_its_event_until_it_unsubscribes() {
        ui_test(async {
            let hub = Arc::new(EventHub::new());
            let seen = Rc::new(RefCell::new(Vec::new()));
            // Registered before the window has its source, as a state module's init() may be.
            let off = {
                let seen = seen.clone();
                on(PlayOutEventName::RecompChanged, move |event| {
                    seen.borrow_mut().push(event.name().as_str())
                })
            };
            let all = Rc::new(Cell::new(0));
            let off_all = {
                let all = all.clone();
                on_any(move |_| all.set(all.get() + 1))
            };
            {
                let hub = hub.clone();
                attach_event_source(move |listener| hub.subscribe(listener));
            }

            // Same thread, same window: delivered before emit returns.
            hub.emit(&library_changed());
            hub.emit(&other_event());
            assert_eq!(*seen.borrow(), ["recomp:changed"]);
            assert_eq!(all.get(), 2);

            // From another thread: delivered on the window's thread, as a task of its own.
            let worker = hub.clone();
            std::thread::spawn(move || worker.emit(&library_changed()))
                .join()
                .unwrap();
            assert_eq!(seen.borrow().len(), 1, "not delivered on the foreign thread");
            settle().await;
            assert_eq!(seen.borrow().len(), 2);

            off();
            off_all();
            hub.emit(&library_changed());
            assert_eq!(seen.borrow().len(), 2);
            assert_eq!(all.get(), 3);
        });
    }

    thread_local! {
        static HEARD: Cell<u32> = const { Cell::new(0) };
        static SHOW: RefCell<Option<Signal<bool>>> = const { RefCell::new(None) };
    }

    #[allow(non_snake_case)]
    fn Listener() -> Element {
        use_api_event(PlayOutEventName::RecompChanged, |_| HEARD.with(|h| h.set(h.get() + 1)));
        rsx! { "listening" }
    }

    #[allow(non_snake_case)]
    fn Root() -> Element {
        let show = use_signal(|| true);
        SHOW.with(|s| *s.borrow_mut() = Some(show));
        rsx! { if show() { Listener {} } }
    }

    #[test]
    fn a_component_stops_listening_when_it_unmounts() {
        ui_test_with_root(Root, async {
            let hub = Arc::new(EventHub::new());
            {
                let hub = hub.clone();
                attach_event_source(move |listener| hub.subscribe(listener));
            }
            settle().await;
            hub.emit(&library_changed());
            assert_eq!(HEARD.with(Cell::get), 1);
            let mut show = SHOW.with(|s| s.borrow().unwrap());
            show.set(false);
            settle().await;
            hub.emit(&library_changed());
            assert_eq!(HEARD.with(Cell::get), 1);
        });
    }
}
