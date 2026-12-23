//! React-shaped hooks on Dioxus 0.7, so a `.tsx` file ports line by line.
//!
//! The renderer is written in React's model: a component function re-runs, hooks compare an explicit dependency
//! list, an effect returns its cleanup. Dioxus' own `use_effect` / `use_memo` track the signals they read instead
//! and have no cleanup. Porting ~300 effects by re-deriving their dependencies from signal reads would change when
//! they run, so this module keeps React's contract:
//!
//! | React                                              | here                                                         |
//! | -------------------------------------------------- | ------------------------------------------------------------ |
//! | `useEffect(() => { ...; return cleanup }, [a, b])` | `use_effect_with((a, b), move \|(a, b)\| { ...; cleanup })`    |
//! | `useEffect(() => { ... }, [])`                     | `use_mount(move \|\| { ... })`                                 |
//! | `useEffect(() => { ... })` (every render)          | `use_effect_every_render(move \|\| { ... })`                   |
//! | `useLayoutEffect(f, deps)`                         | `use_layout_effect_with(deps, f)`                            |
//! | `useMemo(() => v, [a, b])`                         | `use_memo_with((a, b), \|(a, b)\| v)`                          |
//! | `useRef(initial)` (a mutable box)                  | `use_ref(\|\| initial)` -> `CopyValue<T>`                      |
//! | `latest.current = x` on every render               | `use_latest(x)` -> `CopyValue<T>`                            |
//! | `useId()`                                          | `use_id()`                                                   |
//! | `return () => off()`                               | return the `Unsubscribe` itself, or a closure                |
//!
//! See `UI_PORTING.md` for the before/after of each.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::core::{current_scope_id, queue_effect, use_drop, use_hook, Runtime};
use dioxus::signals::{CopyValue, ReadableExt, Signal, WritableExt};

use crate::rt::EffectTicket;
use crate::window_local::WindowLocal;

/// What `() => void` was when a function returned "the way to stop": an unsubscribe, an unregister, a stop
/// function. Call it once (`off()`); dropping it without calling keeps the subscription, as in JS.
pub type Unsubscribe = Box<dyn FnOnce()>;

/// An [`Unsubscribe`] that does nothing.
pub fn noop_unsubscribe() -> Unsubscribe {
    Box::new(|| {})
}

/// One [`Unsubscribe`] that calls every one of `stops` (`for (const off of unsubscribe) off()`).
pub fn unsubscribe_all(stops: Vec<Unsubscribe>) -> Unsubscribe {
    Box::new(move || {
        for stop in stops {
            stop();
        }
    })
}

/// What an effect may return: nothing (`()`), a cleanup closure, an [`Unsubscribe`], or an `Option` of either
/// (`return undefined` on an early exit is `None`).
pub trait IntoCleanup {
    fn into_cleanup(self) -> Option<Unsubscribe>;
}

impl IntoCleanup for () {
    fn into_cleanup(self) -> Option<Unsubscribe> {
        None
    }
}

impl<F: FnOnce() + 'static> IntoCleanup for F {
    fn into_cleanup(self) -> Option<Unsubscribe> {
        Some(Box::new(self))
    }
}

impl<C: IntoCleanup> IntoCleanup for Option<C> {
    fn into_cleanup(self) -> Option<Unsubscribe> {
        self.and_then(IntoCleanup::into_cleanup)
    }
}

/// The early `return` of an effect that has a cleanup on its other path: `return no_cleanup();` where the
/// TypeScript wrote `return` / `return undefined`.
pub fn no_cleanup() -> Option<Unsubscribe> {
    None
}

/// Wrap a cleanup for an effect whose paths return different closures: `return cleanup(move || off());`.
pub fn cleanup(f: impl FnOnce() + 'static) -> Option<Unsubscribe> {
    Some(Box::new(f))
}

struct EffectSlot<D> {
    /// The dependencies of the last render (not of the last run), so two renders with the same dependencies before
    /// the effects ran queue the effect once.
    deps: RefCell<Option<Rc<D>>>,
    cleanup: RefCell<Option<Unsubscribe>>,
}

fn run_cleanup(slot: &RefCell<Option<Unsubscribe>>) {
    let previous = slot.borrow_mut().take();
    if let Some(previous) = previous {
        previous();
    }
}

/// `useEffect(effect, deps)`.
///
/// `deps` is the dependency array as a value: a tuple of the *values* the array listed (`(game_id.clone(), open)`),
/// `()` for `[]`. The effect runs after the render that changed them is in the DOM, gets the dependencies by
/// reference, and returns its cleanup (see [`IntoCleanup`]). The previous cleanup runs before the next run and when
/// the component unmounts.
///
/// Like every hook: call it unconditionally, in the same order on every render.
///
/// Differences from React worth knowing: effects of a parent run before its children's (React: children first), and
/// values are compared with `PartialEq` (React: `Object.is`); wrap a value whose identity matters in
/// `store::Shared`.
pub fn use_effect_with<D, C>(deps: D, effect: impl FnOnce(&D) -> C + 'static)
where
    D: PartialEq + 'static,
    C: IntoCleanup,
{
    let slot = use_hook(|| {
        Rc::new(EffectSlot::<D> {
            deps: RefCell::new(None),
            cleanup: RefCell::new(None),
        })
    });
    {
        let slot = slot.clone();
        use_drop(move || run_cleanup(&slot.cleanup));
    }
    let changed = match slot.deps.borrow().as_ref() {
        Some(previous) => **previous != deps,
        None => true,
    };
    if !changed {
        return;
    }
    let deps = Rc::new(deps);
    *slot.deps.borrow_mut() = Some(deps.clone());
    queue_effect_in_scope(move || {
        run_cleanup(&slot.cleanup);
        let next = effect(&deps).into_cleanup();
        *slot.cleanup.borrow_mut() = next;
    });
}

/// `queue_effect`, with the component as the current scope while the effect runs. Dioxus runs a queued effect with no
/// scope at all, where a `spawn` (or a context lookup) in it panics.
fn queue_effect_in_scope(effect: impl FnOnce() + 'static) {
    let (runtime, scope) = (Runtime::current(), current_scope_id());
    // Until it has run, a zero timeout waits (see `rt::zero_timeout`).
    let ticket = EffectTicket::new();
    queue_effect(move || {
        // Caught inside: Dioxus leaves the scope only when what runs in it returns.
        let done = runtime.in_scope(scope, || playout_shared::panics::catch_panic(effect));
        if let Err(panic) = done {
            // A test fails with its effect.
            if cfg!(test) {
                std::panic::resume_unwind(panic);
            }
            // As in React, an effect that fails counts as a render that did: the page shows it, PlayOut goes on.
            let text = playout_shared::panics::panic_text(&*panic);
            tracing::error!("[playout] effect failed: {text}");
            runtime.throw_error(scope, anyhow::anyhow!(text));
        }
        drop(ticket);
    });
}

/// `useEffect(effect, [])`: once, after the component's first render is in the DOM; the cleanup runs at unmount.
pub fn use_mount<C: IntoCleanup>(effect: impl FnOnce() -> C + 'static) {
    use_effect_with((), move |_| effect());
}

/// `useEffect(effect)` without a dependency array: after every render.
pub fn use_effect_every_render<C: IntoCleanup>(effect: impl FnOnce() -> C + 'static) {
    let slot = use_hook(|| Rc::new(RefCell::new(None::<Unsubscribe>)));
    {
        let slot = slot.clone();
        use_drop(move || run_cleanup(&slot));
    }
    queue_effect_in_scope(move || {
        run_cleanup(&slot);
        let next = effect().into_cleanup();
        *slot.borrow_mut() = next;
    });
}

/// `useLayoutEffect(effect, deps)`.
///
/// In the browser a layout effect ran before the paint. Here the DOM lives in the WebView and the code does not: the
/// effect runs once the render's edits are applied there, and anything it measures comes back asynchronously, so a
/// frame with the unmeasured layout can be painted. Same contract as [`use_effect_with`] otherwise. Where the
/// original relied on "never painted", measure inside one `dom::batch()` (one task in the page) and keep the element
/// hidden (`visibility: hidden` class) until the measurement is in.
pub fn use_layout_effect_with<D, C>(deps: D, effect: impl FnOnce(&D) -> C + 'static)
where
    D: PartialEq + 'static,
    C: IntoCleanup,
{
    use_effect_with(deps, effect)
}

/// `useLayoutEffect(effect, [])`.
pub fn use_layout_mount<C: IntoCleanup>(effect: impl FnOnce() -> C + 'static) {
    use_mount(effect)
}

/// The cleanup-only effect: `useEffect(() => () => stop(), [])`.
pub fn use_unmount(cleanup: impl FnOnce() + 'static) {
    use_drop(cleanup);
}

/// `useMemo(() => compute(a, b), [a, b])`: recompute when the dependencies changed, else the kept value (cloned:
/// make a big result an `Rc<..>` / `store::Shared<..>`).
///
/// Use it where the original memoised for cost or for a stable identity. A cheap expression needs no memo at all:
/// just compute it in the component body.
pub fn use_memo_with<D, T>(deps: D, compute: impl FnOnce(&D) -> T) -> T
where
    D: PartialEq + 'static,
    T: Clone + 'static,
{
    let slot = use_hook(|| Rc::new(RefCell::new(None::<(D, T)>)));
    if let Some((previous, value)) = slot.borrow().as_ref() {
        if *previous == deps {
            return value.clone();
        }
    }
    let value = compute(&deps);
    *slot.borrow_mut() = Some((deps, value.clone()));
    value
}

/// `useRef(initial)` used as a mutable box (`applied.current = true`, a timer id, a flag an effect and a handler
/// share). Not reactive: writing it never re-renders. `Copy`, so closures capture it freely.
///
/// `r.set(v)` / `*r.write() = v` / `r.with_mut(|v| ..)` to write, `r()` or `r.cloned()` (Clone) / `*r.read()` /
/// `r.with(|v| ..)` to read. Never keep a `read()` / `write()` guard across an `.await` or a call that may write the
/// same ref.
///
/// A ref to a DOM element is not this: see `dom::use_node_ref`.
pub fn use_ref<T: 'static>(initial: impl FnOnce() -> T) -> CopyValue<T> {
    use_hook(|| CopyValue::new(initial()))
}

/// The "latest value" ref: `const latest = useRef(x); useEffect(() => { latest.current = x })`. Assigned during
/// every render, so callbacks registered once (a listener, a timer, a focus-engine callback) read the props and
/// closures of the newest render through it.
pub fn use_latest<T: 'static>(value: T) -> CopyValue<T> {
    let mut first = Some(value);
    let mut latest = use_hook(|| CopyValue::new(first.take().expect("first render")));
    if let Some(value) = first {
        latest.set(value);
    }
    latest
}

static NEXT_ID: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

/// `useId()`: a string unique in this window and stable for the life of the component (React's looked like
/// `:r1:`; these look like `:p1:`). For ids of layers, `aria-labelledby`, `<label for>`.
pub fn use_id() -> String {
    use_hook(next_id)
}

/// A new id of the [`use_id`] family, outside a component.
pub fn next_id() -> String {
    let n = NEXT_ID.get() + 1;
    NEXT_ID.set(n);
    format!(":p{n}:")
}

/// A function that re-renders the calling component (`const [, force] = useReducer(x => x + 1, 0)`,
/// `useSyncExternalStore`'s `onChange`). `Send + Sync`, so it may be called from anywhere.
pub fn use_force_update() -> std::sync::Arc<dyn Fn() + Send + Sync> {
    use_hook(dioxus::core::schedule_update)
}

/// `setX(value)` with React's bail-out: write the signal only when the value differs (`PartialEq`), and say whether
/// it did. Use it for every write made from an effect, a subscription or a measurement: Dioxus re-renders on every
/// `set`, even to an equal value, so `useEffect(() => setSize(measure()))` would otherwise render forever.
pub fn set_if_changed<T: PartialEq + 'static>(signal: &mut Signal<T>, value: T) -> bool {
    if *signal.peek() == value {
        return false;
    }
    signal.set(value);
    true
}

// ---------------------------------------------------------------------------------------------------------------
// className composition
// ---------------------------------------------------------------------------------------------------------------

/// One argument of [`cx!`](crate::cx): a class name, or nothing.
pub trait ClassPart {
    /// The class name; `None` for what JavaScript called falsy (`false`, `null`, `undefined`, `''`).
    fn class_part(&self) -> Option<&str>;
}

impl ClassPart for str {
    fn class_part(&self) -> Option<&str> {
        (!self.is_empty()).then_some(self)
    }
}

impl ClassPart for String {
    fn class_part(&self) -> Option<&str> {
        self.as_str().class_part()
    }
}

impl ClassPart for std::borrow::Cow<'_, str> {
    fn class_part(&self) -> Option<&str> {
        self.as_ref().class_part()
    }
}

impl<T: ClassPart + ?Sized> ClassPart for &T {
    fn class_part(&self) -> Option<&str> {
        (**self).class_part()
    }
}

impl<T: ClassPart> ClassPart for Option<T> {
    fn class_part(&self) -> Option<&str> {
        self.as_ref().and_then(ClassPart::class_part)
    }
}

/// Append one [`ClassPart`] to a class list (what [`cx!`](crate::cx) expands to).
pub fn push_class(out: &mut String, part: &(impl ClassPart + ?Sized)) {
    if let Some(name) = part.class_part() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(name);
    }
}

/// `cx('btn', focused && 'is-focused', className)` of lib/cx.ts: join class names, skipping the empty ones.
///
/// ```ignore
/// let class = cx!("btn", focused.then_some("is-focused"), format!("btn--{variant}"), props.class);
/// rsx! { button { class: "{class}" } }
/// ```
///
/// An argument is a `&str`, a `String`, or an `Option` of either: `cond && 'x'` is `cond.then_some("x")`,
/// `cond ? 'a' : 'b'` is `if cond { "a" } else { "b" }`, an optional `className` prop goes in as it is.
#[macro_export]
macro_rules! cx {
    ($($part:expr),* $(,)?) => {{
        let mut out = ::std::string::String::new();
        $( $crate::react::push_class(&mut out, &$part); )*
        out
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{settle, ui_test_with_root};
    use dioxus::prelude::*;

    static LOG: WindowLocal<RefCell<Vec<String>>> = WindowLocal::new(|| RefCell::new(Vec::new()));
    static TICK: GlobalSignal<u32> = Signal::global(|| 0);

    fn log(line: impl Into<String>) {
        LOG.with_mut(|l| l.push(line.into()));
    }

    fn root() -> Element {
        let tick = TICK();
        // Changes on every second tick only.
        let half = tick / 2;
        use_effect_with(half, move |half| {
            let half = *half;
            log(format!("run {half}"));
            move || log(format!("cleanup {half}"))
        });
        use_mount(|| log("mount"));
        let latest = use_latest(tick);
        let doubled = use_memo_with(half, |half| half * 2);
        let id = use_id();
        rsx! {
            div { id: "{id}", "{latest}:{doubled}" }
        }
    }

    #[test]
    fn an_effect_runs_when_its_dependencies_change_and_cleans_up_first() {
        ui_test_with_root(root, async {
            settle().await;
            assert_eq!(LOG.cloned(), vec!["run 0", "mount"]);
            *TICK.write() = 1;
            settle().await;
            // Same dependencies: nothing ran.
            assert_eq!(LOG.cloned(), vec!["run 0", "mount"]);
            *TICK.write() = 2;
            settle().await;
            assert_eq!(LOG.cloned(), vec!["run 0", "mount", "cleanup 0", "run 1"]);
        });
    }

    fn spawning_root() -> Element {
        let tick = TICK();
        use_effect_with(tick, |tick| {
            let tick = *tick;
            spawn(async move { log(format!("with {tick}")) });
        });
        use_mount(|| {
            spawn(async { log("mount") });
        });
        use_effect_every_render(|| {
            spawn(async { log("every render") });
        });
        rsx! {
            div { "{tick}" }
        }
    }

    /// Dioxus runs a queued effect with no scope, where `spawn` panics: the detail and settings screens crashed so.
    #[test]
    fn an_effect_can_spawn_a_task() {
        ui_test_with_root(spawning_root, async {
            settle().await;
            let mut lines = LOG.cloned();
            lines.sort();
            assert_eq!(lines, vec!["every render", "mount", "with 0"]);
            LOG.with_mut(|l| l.clear());
            *TICK.write() = 1;
            settle().await;
            let mut lines = LOG.cloned();
            lines.sort();
            assert_eq!(lines, vec!["every render", "with 1"]);
        });
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(next_id(), next_id());
    }

    #[test]
    fn cx_joins_the_names_that_are_there() {
        let class_name: Option<String> = Some("extra".into());
        let none: Option<String> = None;
        assert_eq!(
            crate::cx!(
                "btn",
                true.then_some("is-focused"),
                false.then_some("is-off"),
                "",
                class_name,
                none,
                format!("btn--{}", "ghost")
            ),
            "btn is-focused extra btn--ghost"
        );
        assert_eq!(crate::cx!(), "");
    }
}
