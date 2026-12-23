//! State that belongs to one window.
//!
//! In Electron every `BrowserWindow` had its own renderer process, so a module-level `let x = ...` in the renderer
//! was one copy per window: PlayOut's window and the overlay's window each had their own stores, focus engine, action
//! layers and so on. Here both windows live in one process, each as its own Dioxus `VirtualDom` on the same (main)
//! thread, so a plain `static` would be shared between them. A [`WindowLocal`] is the replacement for those
//! module-level variables: one value per window, made on first use.
//!
//! ```ignore
//! // TS:  let frozen = false
//! static FROZEN: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
//! FROZEN.with(|f| f.set(true));
//!
//! // TS:  const layers: string[] = [ROOT_LAYER]
//! static LAYERS: WindowLocal<RefCell<Vec<String>>> = WindowLocal::new(|| RefCell::new(vec![ROOT_LAYER.into()]));
//! LAYERS.with_mut(|layers| layers.push(id));
//! let top = LAYERS.with_ref(|layers| layers.last().cloned());
//! ```
//!
//! Which window "now" is: the Dioxus runtime that is current (every component render, event handler, effect and task
//! started with `spawn` / `rt::spawn_detached` / `rt::set_timeout` runs inside its window's runtime). Code that runs
//! outside any runtime (a unit test without `testing::ui_test`, a call from a foreign thread) gets a registry of its
//! own thread, so tests are isolated from each other; UI state is never reachable from another thread (the values are
//! not `Send`), which is why `api_ctx` brings API events onto the window's thread before listeners see them.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use dioxus::core::{Runtime, ScopeId};

/// The values of one window, by the address of their [`WindowLocal`].
#[derive(Default)]
pub struct Registry {
    values: RefCell<HashMap<usize, Rc<dyn Any>>>,
}

impl Registry {
    fn get_or_init<T: 'static>(&self, key: usize, init: impl FnOnce() -> T) -> Rc<T> {
        if let Some(found) = self.values.borrow().get(&key) {
            if let Ok(value) = Rc::clone(found).downcast::<T>() {
                return value;
            }
        }
        // Not under the borrow: `init` may read other window-locals.
        let value = Rc::new(init());
        let mut values = self.values.borrow_mut();
        // `init` itself may have asked for this value (a cycle): the first one made stays.
        if let Some(found) = values.get(&key) {
            if let Ok(existing) = Rc::clone(found).downcast::<T>() {
                return existing;
            }
        }
        values.insert(key, value.clone() as Rc<dyn Any>);
        value
    }

    fn remove(&self, key: usize) {
        self.values.borrow_mut().remove(&key);
    }

    fn clear(&self) {
        // Dropped outside the borrow: a value's Drop may touch other window-locals.
        let old = std::mem::take(&mut *self.values.borrow_mut());
        drop(old);
    }
}

/// What a window's root scope holds (a Dioxus root context), so the registry dies with the window.
#[derive(Clone)]
struct WindowRegistry(Rc<Registry>);

thread_local! {
    /// The registry of code that runs outside every Dioxus runtime on this thread (unit tests, start-up code).
    static THREAD_REGISTRY: RefCell<Rc<Registry>> = RefCell::new(Rc::new(Registry::default()));
    /// The last runtime resolved and its registry: most lookups come from the same window many times in a row.
    static LAST: RefCell<Option<(Weak<Runtime>, Rc<Registry>)>> = const { RefCell::new(None) };
}

/// The registry of the window whose runtime is current, else this thread's own.
pub fn current_registry() -> Rc<Registry> {
    let Some(runtime) = Runtime::try_current() else {
        return THREAD_REGISTRY.with(|r| r.borrow().clone());
    };
    let cached = LAST.with(|last| {
        last.borrow().as_ref().and_then(|(weak, registry)| {
            // The Weak keeps the allocation, so an equal address is the same runtime.
            (Weak::as_ptr(weak) == Rc::as_ptr(&runtime)).then(|| registry.clone())
        })
    });
    if let Some(registry) = cached {
        return registry;
    }
    let registry = match runtime.consume_context::<WindowRegistry>(ScopeId::ROOT) {
        Some(found) => found.0,
        None => {
            runtime
                .provide_context(
                    ScopeId::ROOT,
                    WindowRegistry(Rc::new(Registry::default())),
                )
                .0
        }
    };
    LAST.with(|last| *last.borrow_mut() = Some((Rc::downgrade(&runtime), registry.clone())));
    registry
}

/// The current window's value under `key` (an address that is unique for the life of the program, such as that of
/// a `static`), made by `init` on first use. What [`WindowLocal`] and `store::StoreApi` are built on.
pub fn current_registry_value<T: 'static>(key: usize, init: impl FnOnce() -> T) -> Rc<T> {
    current_registry().get_or_init(key, init)
}

/// Make the current window's registry the one this thread falls back to outside a runtime. `boot` calls it for the
/// first window (PlayOut's own), so code that runs on the UI thread between two runtime entries still finds the main
/// window's state instead of an empty one.
pub fn adopt_as_thread_default() {
    let registry = current_registry();
    THREAD_REGISTRY.with(|r| *r.borrow_mut() = registry);
}

/// Forget every value of the current window (tests: the next use starts from the initial values again).
pub fn reset_all() {
    current_registry().clear();
}

/// One value per window, made by `init` on first use. See the module documentation.
pub struct WindowLocal<T: 'static> {
    init: fn() -> T,
}

impl<T: 'static> WindowLocal<T> {
    pub const fn new(init: fn() -> T) -> Self {
        Self { init }
    }

    fn key(&'static self) -> usize {
        self as *const Self as usize
    }

    /// The value of the current window, kept alive by the handle (so a callback may hold on to it).
    pub fn handle(&'static self) -> Rc<T> {
        current_registry().get_or_init(self.key(), self.init)
    }

    /// Run `f` with the current window's value.
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.handle())
    }

    /// Forget the current window's value: the next use makes it again from `init` (tests, `reset...()` helpers).
    pub fn reset(&'static self) {
        current_registry().remove(self.key());
    }
}

impl<T: 'static> WindowLocal<RefCell<T>> {
    /// Read through the `RefCell`. Do not call anything that writes the same value from inside `f`.
    pub fn with_ref<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.handle().borrow())
    }

    /// Change the value in place. Do not call anything that reads or writes the same value from inside `f`: take
    /// what you need out, drop the borrow, then call out (listeners, handlers).
    pub fn with_mut<R>(&'static self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.handle().borrow_mut())
    }

    /// Replace the value, returning the old one.
    pub fn replace(&'static self, value: T) -> T {
        self.handle().replace(value)
    }

    /// Assign the value (`x = value`).
    pub fn set(&'static self, value: T) {
        let old = self.handle().replace(value);
        drop(old);
    }

    /// A copy of the value.
    pub fn cloned(&'static self) -> T
    where
        T: Clone,
    {
        self.handle().borrow().clone()
    }

    /// Take the value out, leaving its default.
    pub fn take(&'static self) -> T
    where
        T: Default,
    {
        self.handle().take()
    }
}

impl<T: Copy + 'static> WindowLocal<Cell<T>> {
    pub fn get(&'static self) -> T {
        self.handle().get()
    }

    pub fn set(&'static self, value: T) {
        self.handle().set(value)
    }

    pub fn replace(&'static self, value: T) -> T {
        self.handle().replace(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static COUNTER: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(7));
    static NAMES: WindowLocal<RefCell<Vec<String>>> = WindowLocal::new(|| RefCell::new(Vec::new()));

    #[test]
    fn a_value_is_made_once_and_kept() {
        assert_eq!(COUNTER.get(), 7);
        COUNTER.set(8);
        assert_eq!(COUNTER.get(), 8);
        NAMES.with_mut(|n| n.push("a".into()));
        assert_eq!(NAMES.cloned(), vec!["a".to_string()]);
        COUNTER.reset();
        assert_eq!(COUNTER.get(), 7);
    }

    #[test]
    fn each_window_has_its_own_value() {
        let first = dioxus::core::VirtualDom::new(dioxus::core::VNode::empty);
        let second = dioxus::core::VirtualDom::new(dioxus::core::VNode::empty);
        first.in_runtime(|| COUNTER.set(1));
        second.in_runtime(|| COUNTER.set(2));
        assert_eq!(first.in_runtime(|| COUNTER.get()), 1);
        assert_eq!(second.in_runtime(|| COUNTER.get()), 2);
        // Outside both: the thread's own.
        assert_eq!(COUNTER.get(), 7);
    }
}
