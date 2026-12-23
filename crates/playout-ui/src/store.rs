//! The zustand replacement.
//!
//! A zustand store file looked like this:
//!
//! ```ts
//! export interface SystemState { status: SystemStatus | null; loaded: boolean; refresh(): Promise<void> }
//! export const useSystemStore = create<SystemState>()((set, get) => ({
//!   status: null,
//!   loaded: false,
//!   async refresh() { set({ status: await api.getSystemStatus(), loaded: true }) }
//! }))
//! api.on('system:status', (status) => useSystemStore.setState({ status }))
//! ```
//!
//! and maps to:
//!
//! ```ignore
//! /// The data of the store: the fields of the TS interface that are not functions.
//! #[derive(Debug, Clone, PartialEq, Default)]
//! pub struct SystemState { pub status: Option<SystemStatus>, pub loaded: bool }
//!
//! /// `useSystemStore` outside components: `.get_state()`, `.set_state(..)`, `.subscribe(..)`.
//! pub static SYSTEM_STORE: StoreApi<SystemState> = create(SystemState::default);
//!
//! /// `useSystemStore(selector)` in components.
//! pub fn use_system_store<S: PartialEq + 'static>(selector: impl Fn(&SystemState) -> S + 'static) -> S {
//!     SYSTEM_STORE.use_select(selector)
//! }
//!
//! /// The actions: the functions of the TS interface, as methods of the store.
//! impl StoreApi<SystemState> {
//!     pub async fn refresh(&'static self) {
//!         match api().get_system_status().await {
//!             Ok(status) => self.set_state(|s| { s.status = Some(status); s.loaded = true }),
//!             Err(err) => warn!("[playout:system] refresh failed: {err}"),
//!         }
//!     }
//! }
//!
//! /// What the module did when it was imported (`api.on(...)`, `store.subscribe(...)`): Rust has no import side
//! /// effects, so each state module has `pub fn init()`, called once per window by `state::init()`.
//! pub fn init() {
//!     api_ctx::on(PlayOutEventName::SystemStatus, |event| {
//!         if let PlayOutEvent::SystemStatus(status) = event {
//!             SYSTEM_STORE.set_state(|s| s.status = Some(status.clone()));
//!         }
//!     });
//! }
//! ```
//!
//! | zustand                                             | here                                                    |
//! | --------------------------------------------------- | ------------------------------------------------------- |
//! | `create<T>()((set, get) => ({...}))`                | `pub static X_STORE: StoreApi<T> = create(init_fn);`    |
//! | `const v = useXStore((s) => s.v)`                   | `let v = use_x_store(\|s\| s.v.clone());`                 |
//! | `const state = useXStore()`                         | `let state = X_STORE.use_state();` (`Rc<T>`)            |
//! | `const act = useXStore((s) => s.act)` ... `act(a)`  | no hook: call `X_STORE.act(a)` where it was called      |
//! | `useXStore.getState().v`                            | `X_STORE.get_state().v`                                 |
//! | `useXStore.getState().act(a)`                       | `X_STORE.act(a)`                                        |
//! | `set({ v })` / `useXStore.setState({ v })`          | `X_STORE.set_state(\|s\| s.v = v)`                        |
//! | `set((s) => ({ n: s.n + 1 }))`                      | `X_STORE.set_state(\|s\| s.n += 1)`                       |
//! | `get().v` inside an action                          | `self.get_state().v`                                    |
//! | `useXStore.subscribe((state, previous) => ...)`     | `X_STORE.subscribe(\|state, previous\| ...)` -> `Unsubscribe` |
//!
//! **One store per window.** A `StoreApi` static is only the key: its state lives in the window that is current
//! (`window_local`), as each Electron window had its own copy of every store. So a store is read and written on the
//! UI thread, inside the window's runtime (components, handlers, effects, `spawn` / `rt::spawn_detached` tasks,
//! `api_ctx::on` listeners, timers) or in a test.
//!
//! **Snapshots, not guards.** `get_state()` hands out an `Rc<T>` snapshot, like the immutable object zustand
//! returned: it stays valid (and unchanged) when the store changes, and nothing can be "already borrowed". The price:
//! `set_state` clones the state before changing it. Keep big collections in [`Shared`] so that clone is a pointer
//! copy, and replace them as a whole (`s.games = Shared::new(next)`), as the TypeScript replaced arrays.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

use dioxus::core::{schedule_update, use_drop, use_hook};

use crate::react::Unsubscribe;
use crate::window_local::current_registry_value;

type Listener<T> = Rc<dyn Fn(&T, &T)>;

/// The state of one store in one window.
struct StoreCell<T> {
    state: RefCell<Rc<T>>,
    listeners: RefCell<Vec<(u64, Listener<T>)>>,
    next_listener: Cell<u64>,
}

/// A store: the object zustand's `create` returned (`useXStore`), minus the hook call syntax. Make one with
/// [`create`] in a `static`. See the module documentation for the whole mapping.
pub struct StoreApi<T: 'static> {
    init: fn() -> T,
}

/// `create<T>()(...)`: a store whose first state is `init()`.
///
/// `init` must not capture anything (it is a `fn`): the initial state of a zustand store was a literal too. State
/// read from elsewhere at creation (`resolveLanguage('')`) is computed inside `init`.
pub const fn create<T: 'static>(init: fn() -> T) -> StoreApi<T> {
    StoreApi { init }
}

impl<T: 'static> StoreApi<T> {
    fn cell(&'static self) -> Rc<StoreCell<T>> {
        let init = self.init;
        current_registry_value(self as *const Self as usize, move || StoreCell {
            state: RefCell::new(Rc::new(init())),
            listeners: RefCell::new(Vec::new()),
            next_listener: Cell::new(0),
        })
    }

    /// `getState()`: the state now, as a snapshot that later changes do not touch.
    pub fn get_state(&'static self) -> Rc<T> {
        self.cell().state.borrow().clone()
    }

    /// Read something out of the state without keeping the snapshot: `X_STORE.with(|s| s.items.len())`.
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.get_state())
    }

    /// `getInitialState()`.
    pub fn get_initial_state(&'static self) -> T {
        (self.init)()
    }

    /// `subscribe((state, previous) => ...)`: called after every `set_state`, on this window's thread. Returns the
    /// function that stops it.
    pub fn subscribe(&'static self, listener: impl Fn(&T, &T) + 'static) -> Unsubscribe {
        let cell = self.cell();
        let id = cell.next_listener.get() + 1;
        cell.next_listener.set(id);
        cell.listeners.borrow_mut().push((id, Rc::new(listener)));
        let weak = Rc::downgrade(&cell);
        Box::new(move || {
            if let Some(cell) = weak.upgrade() {
                cell.listeners.borrow_mut().retain(|(other, _)| *other != id);
            }
        })
    }

    fn publish(&'static self, cell: &StoreCell<T>, next: Rc<T>) {
        let previous = cell.state.replace(next);
        // Copied first: a listener may subscribe, unsubscribe or set the state again while it runs.
        let listeners: Vec<Listener<T>> = cell
            .listeners
            .borrow()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            // The state as it stands, as zustand passed it: an earlier listener may have set it again.
            let state = cell.state.borrow().clone();
            listener(&state, &previous);
        }
    }

    /// `setState(next, true)`: replace the whole state.
    pub fn replace_state(&'static self, next: T) {
        let cell = self.cell();
        self.publish(&cell, Rc::new(next));
    }

    /// Back to the initial state (tests: `useXStore.setState(useXStore.getInitialState(), true)`). Listeners stay.
    pub fn reset(&'static self) {
        self.replace_state((self.init)());
    }
}

impl<T: Clone + 'static> StoreApi<T> {
    /// `setState(partial)` / `set((s) => ...)`: change the state in place. The closure gets a copy of the current
    /// state; when it returns, that copy is the new state and every subscriber is told (always, as zustand did for
    /// any new object; components only re-render when what they selected changed).
    ///
    /// The closure must only assign: no `.await` (it is not async), no calls into other stores' actions or into
    /// anything that sets this store again (do those after `set_state` returns, with values read before).
    pub fn set_state(&'static self, update: impl FnOnce(&mut T)) {
        let cell = self.cell();
        let mut next = (**cell.state.borrow()).clone();
        update(&mut next);
        self.publish(&cell, Rc::new(next));
    }

    /// Like [`StoreApi::set_state`], for an update that may turn out to change nothing: return `false` from the
    /// closure to keep the old state and tell nobody (`set((s) => (same ? s : {...}))`).
    pub fn set_state_if(&'static self, update: impl FnOnce(&mut T) -> bool) {
        let cell = self.cell();
        let mut next = (**cell.state.borrow()).clone();
        if update(&mut next) {
            self.publish(&cell, Rc::new(next));
        }
    }
}

impl<T: 'static> StoreApi<T> {
    /// `useXStore(selector)`: the selected value, and a re-render of the calling component whenever a `set_state`
    /// changes what the selector returns (compared with `PartialEq`; zustand compared with `Object.is`, so select
    /// small values, or [`Shared`] ones, exactly as the TypeScript selected one field per hook call).
    ///
    /// A hook: call it unconditionally at the top of the component. The value is a plain value, not a signal: list
    /// it in the dependencies of `use_effect_with` / `use_memo_with` like a React dependency.
    pub fn use_select<S: PartialEq + 'static>(
        &'static self,
        selector: impl Fn(&T) -> S + 'static,
    ) -> S {
        // The newest selector (it may capture props) is the one the subscription uses.
        let selector: Rc<dyn Fn(&T) -> S> = Rc::new(selector);
        let current = use_hook(|| Rc::new(RefCell::new(selector.clone())));
        *current.borrow_mut() = selector.clone();
        let stop = use_hook(|| {
            let update = schedule_update();
            let current = current.clone();
            let stop = self.subscribe(move |state, previous| {
                let select = current.borrow().clone();
                if select(state) != select(previous) {
                    update();
                }
            });
            Rc::new(RefCell::new(Some(stop)))
        });
        use_drop(move || {
            if let Some(stop) = stop.borrow_mut().take() {
                stop();
            }
        });
        selector(&self.get_state())
    }

    /// `useXStore()` without a selector: the whole state, re-rendering on every change. Prefer
    /// [`StoreApi::use_select`].
    pub fn use_state(&'static self) -> Rc<T> {
        let stop = use_hook(|| {
            let update = schedule_update();
            let stop = self.subscribe(move |_, _| update());
            Rc::new(RefCell::new(Some(stop)))
        });
        use_drop(move || {
            if let Some(stop) = stop.borrow_mut().take() {
                stop();
            }
        });
        self.get_state()
    }
}

/// A value with JavaScript's object identity: cheap to clone (a pointer), equal only to itself (`===`).
///
/// For the fields of a store's state that hold a big collection or object (`games`, `platforms`, a settings
/// record): cloning the state for `set_state` then costs nothing, a selector that returns the field re-renders only
/// when the field was *replaced*, and `if (previous.games !== state.games)` ports as `previous.games != state.games`.
/// Replace, never mutate: `s.games = Shared::new(next_vec)`.
pub struct Shared<T: ?Sized>(Rc<T>);

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self(Rc::new(value))
    }

    /// A changed copy as a new value (`[...list, item]`, `{ ...obj, field }`): clone the content, let `change` edit
    /// it, wrap it again.
    pub fn updated(&self, change: impl FnOnce(&mut T)) -> Self
    where
        T: Clone,
    {
        let mut next = (*self.0).clone();
        change(&mut next);
        Self::new(next)
    }
}

impl<T: ?Sized> Shared<T> {
    /// `a === b`.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Rc::ptr_eq(&a.0, &b.0)
    }

    pub fn as_rc(&self) -> &Rc<T> {
        &self.0
    }
}

impl<T: ?Sized> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: ?Sized> Eq for Shared<T> {}

impl<T: ?Sized> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized> From<Rc<T>> for Shared<T> {
    fn from(value: Rc<T>) -> Self {
        Self(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{settle, ui_test_with_root};
    use crate::window_local::WindowLocal;
    use dioxus::prelude::*;

    #[derive(Debug, Clone, PartialEq, Default)]
    struct CounterState {
        count: i32,
        label: String,
        items: Shared<Vec<String>>,
    }

    static COUNTER_STORE: StoreApi<CounterState> = create(CounterState::default);

    impl StoreApi<CounterState> {
        fn increment(&'static self) {
            self.set_state(|s| s.count += 1);
        }
    }

    #[test]
    fn get_set_and_subscribe_work_outside_components() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let stop = {
            let seen = seen.clone();
            COUNTER_STORE.subscribe(move |state, previous| {
                seen.borrow_mut().push((previous.count, state.count))
            })
        };
        let before = COUNTER_STORE.get_state();
        COUNTER_STORE.increment();
        COUNTER_STORE.set_state(|s| s.label = "x".into());
        // A snapshot does not move.
        assert_eq!(before.count, 0);
        assert_eq!(COUNTER_STORE.get_state().count, 1);
        assert_eq!(*seen.borrow(), vec![(0, 1), (1, 1)]);
        stop();
        COUNTER_STORE.increment();
        assert_eq!(seen.borrow().len(), 2);
        COUNTER_STORE.reset();
        let state = COUNTER_STORE.get_state();
        // Field by field: a `Shared` is equal only to itself, so two default states are not `==`.
        assert_eq!((state.count, state.label.as_str(), state.items.len()), (0, "", 0));
    }

    #[test]
    fn a_listener_may_set_the_state_again() {
        let stop = COUNTER_STORE.subscribe(|state, _| {
            if state.count == 1 {
                COUNTER_STORE.set_state(|s| s.count = 10);
            }
        });
        COUNTER_STORE.increment();
        assert_eq!(COUNTER_STORE.get_state().count, 10);
        stop();
    }

    #[test]
    fn a_later_listener_gets_the_state_an_earlier_one_set() {
        COUNTER_STORE.reset();
        let stop_first = COUNTER_STORE.subscribe(|state, _| {
            if state.count == 1 {
                COUNTER_STORE.set_state(|s| s.count = 10);
            }
        });
        let seen = Rc::new(RefCell::new(Vec::new()));
        let stop_second = {
            let seen = seen.clone();
            COUNTER_STORE.subscribe(move |state, previous| {
                seen.borrow_mut().push((previous.count, state.count))
            })
        };
        COUNTER_STORE.increment();
        assert_eq!(*seen.borrow(), vec![(1, 10), (0, 10)]);
        stop_first();
        stop_second();
        COUNTER_STORE.reset();
    }

    #[test]
    fn shared_is_equal_only_to_itself() {
        let a = Shared::new(vec![1, 2]);
        let b = a.clone();
        let c = Shared::new(vec![1, 2]);
        assert!(a == b);
        assert!(a != c);
        assert_eq!(*a.updated(|v| v.push(3)), vec![1, 2, 3]);
        assert_eq!(a.len(), 2);
    }

    static RENDERS: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(0));

    fn root() -> Element {
        let count = COUNTER_STORE.use_select(|s| s.count);
        RENDERS.set(RENDERS.get() + 1);
        rsx! { "{count}" }
    }

    #[test]
    fn a_component_re_renders_only_when_its_selection_changes() {
        ui_test_with_root(root, async {
            settle().await;
            assert_eq!(RENDERS.get(), 1);
            COUNTER_STORE.set_state(|s| s.label = "other field".into());
            settle().await;
            assert_eq!(RENDERS.get(), 1);
            COUNTER_STORE.increment();
            settle().await;
            assert_eq!(RENDERS.get(), 2);
        });
    }
}
