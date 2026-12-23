use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::{EventListener, Unsubscribe, IPC_EVENT_CHANNEL};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use tracing::error;

use crate::host::{host, BrowserWindow, Host};
use crate::main_process::catch_panic;

/// A main-process listener for one event (TS `(payload: PlayOutEvents[E]) => void`): it gets the event, whose
/// variant carries the payload.
type Listener = Arc<dyn Fn(&PlayOutEvent) + Send + Sync>;

/// Sends an event to the UI. TS: `(channel, message: { event, payload })`; a [`PlayOutEvent`] is that message (it
/// serializes as `{ "event": .., "payload": .. }`).
pub type Broadcast = Arc<dyn Fn(&str, &PlayOutEvent) + Send + Sync>;

#[derive(Default)]
struct EventBusInner {
    next_id: u64,
    /// Per event, the listeners in the order they subscribed (a JS Set iterates in insertion order).
    listeners: HashMap<PlayOutEventName, Vec<(u64, Listener)>>,
    /// PORT-NOTE: added. Listeners for every event (see [`EventBus::on_any`]).
    any: Vec<(u64, Listener)>,
}

/// Typed event bus: every emit reaches the renderer (through `broadcast`) and main-process subscribers.
/// `broadcast` is injected so the bus stays free of the host for unit tests.
///
/// Cloning gives another handle on the same bus.
#[derive(Clone)]
pub struct EventBus {
    broadcast: Option<Broadcast>,
    inner: Arc<Mutex<EventBusInner>>,
}

impl Default for EventBus {
    /// A bus that broadcasts nowhere (TS `new EventBus()`).
    fn default() -> Self {
        Self::new(None)
    }
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("broadcast", &self.broadcast.is_some())
            .finish()
    }
}

/// What a panic carried, as text (the `err` of the TS `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Run one listener; its failure (TS: a throw) is logged and never reaches the emitter or the other listeners.
fn call_listener(name: PlayOutEventName, listener: &Listener, event: &PlayOutEvent) {
    if let Err(panic) = catch_panic(|| listener(event)) {
        error!(
            "event listener for {} failed: {}",
            name.as_str(),
            panic_text(panic.as_ref())
        );
    }
}

impl EventBus {
    /// `broadcast`: None sends nowhere (the TS default `() => {}`).
    pub fn new(broadcast: Option<Broadcast>) -> Self {
        Self {
            broadcast,
            inner: Arc::new(Mutex::new(EventBusInner::default())),
        }
    }

    /// A bus that sends through `broadcast`, given as a plain closure.
    pub fn with_broadcast(broadcast: impl Fn(&str, &PlayOutEvent) + Send + Sync + 'static) -> Self {
        Self::new(Some(Arc::new(broadcast)))
    }

    /// TS `emit(event, payload)`: the event name is the variant. Takes the event by value or by reference.
    pub fn emit(&self, event: impl Borrow<PlayOutEvent>) {
        let event: &PlayOutEvent = event.borrow();
        if let Some(broadcast) = &self.broadcast {
            // A failing broadcast (TS: a throw) must not keep the event from the listeners: the window may be gone.
            let _ = catch_panic(|| broadcast(IPC_EVENT_CHANNEL, event));
        }
        let name = event.name();
        // No listener runs under the lock, so it may subscribe, unsubscribe or emit while it runs.
        let any: Vec<Listener> = self
            .inner
            .lock()
            .any
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in any {
            call_listener(name, &listener, event);
        }
        // The event's own listeners are looked up one at a time, as a JS Set is iterated: one removed by an earlier
        // listener of this emit is not called any more, one added by it is. The ids only grow, in list order.
        let mut last = 0;
        loop {
            let next = self.inner.lock().listeners.get(&name).and_then(|list| {
                list.iter()
                    .find(|(id, _)| *id > last)
                    .map(|(id, listener)| (*id, Arc::clone(listener)))
            });
            let Some((id, listener)) = next else { break };
            last = id;
            call_listener(name, &listener, event);
        }
    }

    /// Call `listener` on every emit of `event`; the returned function removes it (calling it twice is harmless).
    pub fn on(
        &self,
        event: PlayOutEventName,
        listener: impl Fn(&PlayOutEvent) + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = {
            let mut inner = self.inner.lock();
            inner.next_id += 1;
            let id = inner.next_id;
            inner
                .listeners
                .entry(event)
                .or_default()
                .push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                // Dropped after the lock is let go: what the listener owns may use the bus when it is dropped.
                let removed = inner.lock().listeners.get_mut(&event).and_then(|list| {
                    let at = list.iter().position(|(other, _)| *other == id)?;
                    Some(list.remove(at))
                });
                drop(removed);
            }
        })
    }

    /// PORT-NOTE: added (no TS counterpart). Call `listener` on every emit of every event. In TypeScript only
    /// the renderer could hear everything (through the IPC channel); here the API implementation (`PlayOutApi::on`)
    /// and in-process observers subscribe directly. They stand in for the renderer, so they are called where it was
    /// sent the event: before the event's own listeners, whose own emits therefore arrive after this one.
    pub fn on_any(&self, listener: EventListener) -> Unsubscribe {
        let id = {
            let mut inner = self.inner.lock();
            inner.next_id += 1;
            let id = inner.next_id;
            inner.any.push((id, listener));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                let mut bus = inner.lock();
                let at = bus.any.iter().position(|(other, _)| *other == id);
                let removed = at.map(|at| bus.any.remove(at));
                // Dropped after the lock is let go, as in `on`.
                drop(bus);
                drop(removed);
            }
        })
    }
}

/// A window the bus can send to (a [`BrowserWindow`], or a fake in tests).
pub trait BroadcastTarget {
    /// TS `webContents.send(channel, message)`.
    fn send(&self, channel: &str, message: &PlayOutEvent);
    fn is_destroyed(&self) -> bool;
}

impl BroadcastTarget for BrowserWindow {
    fn send(&self, _channel: &str, message: &PlayOutEvent) {
        // The host has one event channel (IPC_EVENT_CHANNEL), so the channel name is not passed on.
        self.send_event(message)
    }

    fn is_destroyed(&self) -> bool {
        BrowserWindow::is_destroyed(self)
    }
}

/// What a broadcast target function may return: one window, several (main and overlay), or none yet.
#[derive(Debug, Clone, PartialEq)]
pub enum BroadcastTargets<T = BrowserWindow> {
    One(Option<T>),
    Many(Vec<Option<T>>),
}

impl<T> Default for BroadcastTargets<T> {
    /// None yet.
    fn default() -> Self {
        BroadcastTargets::One(None)
    }
}

impl<T> BroadcastTargets<T> {
    /// No window named.
    pub fn none() -> Self {
        BroadcastTargets::One(None)
    }

    /// One window.
    pub fn one(target: T) -> Self {
        BroadcastTargets::One(Some(target))
    }

    /// The windows named, without the gaps (TS `list.filter((w) => !!w)`).
    fn named(self) -> Vec<T> {
        match self {
            BroadcastTargets::One(target) => target.into_iter().collect(),
            BroadcastTargets::Many(targets) => targets.into_iter().flatten().collect(),
        }
    }
}

impl<T> From<T> for BroadcastTargets<T> {
    fn from(target: T) -> Self {
        BroadcastTargets::One(Some(target))
    }
}

impl<T> From<Option<T>> for BroadcastTargets<T> {
    fn from(target: Option<T>) -> Self {
        BroadcastTargets::One(target)
    }
}

impl<T> From<Vec<Option<T>>> for BroadcastTargets<T> {
    fn from(targets: Vec<Option<T>>) -> Self {
        BroadcastTargets::Many(targets)
    }
}

impl<T> From<Vec<T>> for BroadcastTargets<T> {
    fn from(targets: Vec<T>) -> Self {
        BroadcastTargets::Many(targets.into_iter().map(Some).collect())
    }
}

/// The windows to send to: the windows `targets` names, or `all()` when it names none (the bus starts before the
/// main window exists). A named window that is destroyed is skipped, never a reason to fall back to every window, so
/// the store sign-in windows still get no app events while the app is shutting down. `excluded` (the parked main
/// window: window_park.rs) still counts as named, so leaving it out never falls back to every window either.
///
/// Two targets are the same window when they compare equal (TS: the same object).
pub fn broadcast_windows<T>(
    targets: impl Into<BroadcastTargets<T>>,
    all: impl FnOnce() -> Vec<T>,
    excluded: Option<&T>,
) -> Vec<T>
where
    T: BroadcastTarget + PartialEq,
{
    let named = targets.into().named();
    let chosen = if named.is_empty() { all() } else { named };
    // `[...new Set(chosen)]`: each window once, in the order first seen.
    let mut unique: Vec<T> = Vec::with_capacity(chosen.len());
    for window in chosen {
        if !unique.contains(&window) {
            unique.push(window);
        }
    }
    unique
        .into_iter()
        .filter(|w| !w.is_destroyed() && Some(w) != excluded)
        .collect()
}

/// Names the windows to broadcast to; read on every emit.
pub type BroadcastTargetFn = Arc<dyn Fn() -> BroadcastTargets<BrowserWindow> + Send + Sync>;
/// Names the window left out for now; read on every emit.
pub type BroadcastExcludedFn = Arc<dyn Fn() -> Option<BrowserWindow> + Send + Sync>;

/// Broadcast to the app's own windows: the main window and the overlay (ARCHITECTURE.md §4.8: the store sign-in
/// windows must not receive app events). `target` is read on every emit because the windows are created after the
/// bus, and may return one window or a list. Until it returns any, and without a target, every window receives the
/// event (the pre-accounts behaviour). `excluded` names a window left out for now (the parked main window).
///
/// PORT-NOTE: the TS loaded Electron lazily here (hence the Promise) so the module could be imported without it;
/// the port takes the program's host ([`host()`]) at this point instead. Still `async`, as callers await it.
pub async fn create_renderer_broadcast(
    target: Option<BroadcastTargetFn>,
    excluded: Option<BroadcastExcludedFn>,
) -> Broadcast {
    create_renderer_broadcast_for(host(), target, excluded)
}

/// [`create_renderer_broadcast`] on a given host (the injected form: tests, and code that already holds its host).
pub fn create_renderer_broadcast_for(
    host: Arc<dyn Host>,
    target: Option<BroadcastTargetFn>,
    excluded: Option<BroadcastExcludedFn>,
) -> Broadcast {
    Arc::new(move |channel: &str, message: &PlayOutEvent| {
        let targets = target.as_ref().map(|target| target()).unwrap_or_default();
        let excluded = excluded.as_ref().and_then(|excluded| excluded());
        let windows = broadcast_windows(
            targets,
            || {
                host.all_windows()
                    .into_iter()
                    .map(|id| BrowserWindow::from_id(&host, id))
                    .collect()
            },
            excluded.as_ref(),
        );
        for win in windows {
            // One window going away must not keep the event from the other.
            let _ = catch_panic(|| win.send(channel, message));
        }
    })
}
