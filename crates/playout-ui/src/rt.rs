//! Tasks and timers of a window's event loop: what `setTimeout`, `setInterval`, a promise nobody awaits,
//! `Date.now()` and `performance.now()` were in the renderer.
//!
//! Everything here runs on the UI thread inside the window's Dioxus runtime, so callbacks may touch signals, stores
//! and window-locals (none of which are `Send`). The clock is tokio's: `#[tokio::test(start_paused = true)]` and
//! `testing::ui_test` make timers and both clocks follow `tokio::time::advance`, like vitest's fake timers.
//!
//! | TypeScript                                   | Rust                                                        |
//! | -------------------------------------------- | ----------------------------------------------------------- |
//! | `const timer = setTimeout(f, ms)`            | `let timer = set_timeout(ms, f);`                           |
//! | `clearTimeout(timer)`                        | `clear_timeout(timer);` (an `Option<Timer>` is accepted too) |
//! | `setInterval(f, ms)` / `clearInterval(t)`    | `set_interval(ms, f)` / `clear_interval(t)`                 |
//! | `setTimeout(f, 0)`, `queueMicrotask(f)`      | `set_timeout(0, f)` / `queue_microtask(f)`                  |
//! | `void promise`, `promise.catch(log)`         | `spawn_detached(async move { ... })`                        |
//! | `await new Promise(r => setTimeout(r, ms))`  | `sleep_ms(ms).await`                                        |
//! | `await new Promise(r => setTimeout(r, 0))`   | `zero_timeout().await`                                      |
//! | `Date.now()`                                 | `date_now()` (`i64` ms)                                     |
//! | `performance.now()`                          | `performance_now()` (`f64` ms)                              |
//!
//! Timers are **not** tied to the component that started them (as in JS): they fire unless cleared. A component
//! clears its timers in its effect cleanup, exactly where the TypeScript called `clearTimeout`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use dioxus::core::{Runtime, RuntimeGuard, ScopeId, Task};
use futures::channel::oneshot;
use playout_shared::panics::{catch_panic, catch_panic_async, panic_text};

use crate::window_local::WindowLocal;

/// A timer started by [`set_timeout`] or [`set_interval`] (what `ReturnType<typeof setTimeout>` was).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timer(u64);

struct TimerEntry {
    task: Task,
    runtime: Rc<Runtime>,
}

#[derive(Default)]
struct Timers {
    next: Cell<u64>,
    live: RefCell<HashMap<u64, TimerEntry>>,
}

static TIMERS: WindowLocal<Timers> = WindowLocal::new(Timers::default);

fn runtime() -> Rc<Runtime> {
    Runtime::try_current().unwrap_or_else(|| {
        panic!(
            "playout_ui::rt: tasks and timers need a window's Dioxus runtime. In the app every component, event \
             handler, effect and task has one; in a test wrap the body in `crate::testing::ui_test(async {{ ... }})`."
        )
    })
}

/// Run `f` in the root scope of the current window's runtime (so `document::eval`, `spawn` and context lookups work
/// from code that is not inside a component: a store, a timer, a listener).
pub fn in_root_scope<R>(f: impl FnOnce() -> R) -> R {
    // Dioxus leaves the scope only when `f` returns: a panic goes on after it was left. Not `catch_panic`: whether
    // somebody catches the panic is as it was.
    let done = runtime().in_scope(ScopeId::ROOT, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
    });
    done.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Whether a window's runtime is current (false in plain unit tests and on foreign threads).
pub fn has_runtime() -> bool {
    Runtime::try_current().is_some()
}

/// Whether the current window is rendering its components now. Dioxus catches a component's panic itself and shows it in
/// the page, so PlayOut's panic hook must not end the program for it (`playout_shared::panics::set_caught_elsewhere`).
pub fn is_rendering() -> bool {
    Runtime::try_current().is_some_and(|runtime| runtime.vdom_is_rendering())
}

/// What an uncaught error was in the renderer: a line in the console; the window went on. In this crate's own tests the
/// panic goes on instead, so an assertion in a task or a timer still fails its test.
fn uncaught(panic: Box<dyn std::any::Any + Send>) {
    if cfg!(test) {
        std::panic::resume_unwind(panic);
    }
    tracing::error!("[playout] uncaught error: {}", panic_text(&*panic));
}

async fn guarded(future: impl Future<Output = ()>) {
    if let Err(panic) = catch_panic_async(future).await {
        uncaught(panic);
    }
}

/// Dioxus' `spawn` (a task that ends with the component that started it), with a panic in `future` ending this task
/// only.
pub fn spawn(future: impl Future<Output = ()> + 'static) -> Task {
    dioxus::core::spawn(guarded(future))
}

/// Start a future that nothing cancels: a promise the TypeScript did not await (`void store.refresh()`,
/// `api.foo().catch(...)`, a `.then()` chain started in an event handler). It keeps running when the component that
/// started it unmounts, as a JS promise does.
///
/// Use [`spawn`] instead when the future only feeds the component's local state: that one is cancelled
/// with the component, which is what the `let live = true ... if (!live) return` flag of the original did.
pub fn spawn_detached(future: impl Future<Output = ()> + 'static) -> Task {
    in_root_scope(|| dioxus::core::spawn_forever(guarded(future)))
}

/// Wait `ms` milliseconds (tokio's clock).
pub async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// How many effects of the current window are queued and have not run.
static PENDING_EFFECTS: WindowLocal<Cell<usize>> = WindowLocal::new(|| Cell::new(0));

/// One effect's count in [`PENDING_EFFECTS`], until it has run or was dropped with its component.
pub(crate) struct EffectTicket(Rc<Cell<usize>>);

impl EffectTicket {
    pub(crate) fn new() -> Self {
        let pending = PENDING_EFFECTS.handle();
        pending.set(pending.get() + 1);
        Self(pending)
    }
}

impl Drop for EffectTicket {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// How often [`zero_timeout`] looks again when effects keep asking for new renders.
const MAX_COMMIT_WAITS: u32 = 200;

/// `await new Promise(r => setTimeout(r, 0))`: go on once what is due to render has rendered, is in the page, and its
/// effects have run (renders those effects ask for included).
///
/// PORT-NOTE: React had finished the commit an event handler or an effect caused before any timer ran, so a zero
/// timeout meant "after this commit". Dioxus polls the tasks that are due first, and holds the effects back until the
/// page has applied the render: a plain wait of 0 ms ends before the new components have run their mount effects (and,
/// for one, registered with the focus engine).
pub async fn zero_timeout() {
    sleep_ms(0).await;
    for _ in 0..MAX_COMMIT_WAITS {
        // An effect of the root scope: Dioxus runs it when nothing is left to render, before every other effect.
        let (sender, receiver) = oneshot::channel::<usize>();
        in_root_scope(|| {
            dioxus::core::queue_effect(move || {
                let _ = sender.send(PENDING_EFFECTS.get());
            });
        });
        // `Err`: the window is closing.
        if receiver.await.unwrap_or(0) == 0 {
            return;
        }
    }
}

fn register(make: impl FnOnce(u64) -> Task) -> Timer {
    let timers = TIMERS.handle();
    let id = timers.next.get() + 1;
    timers.next.set(id);
    let task = make(id);
    timers.live.borrow_mut().insert(
        id,
        TimerEntry {
            task,
            runtime: runtime(),
        },
    );
    Timer(id)
}

/// `setTimeout(callback, ms)`: run `callback` once after `ms` milliseconds, unless cleared first. With 0 it runs after
/// the commit that is under way (see [`zero_timeout`]).
pub fn set_timeout(ms: u64, callback: impl FnOnce() + 'static) -> Timer {
    let timers = TIMERS.handle();
    register(move |id| {
        spawn_detached(async move {
            if ms == 0 {
                zero_timeout().await;
            } else {
                sleep_ms(ms).await;
            }
            // Forgotten before the callback runs, so the callback may start a new timer or clear this one freely.
            timers.live.borrow_mut().remove(&id);
            callback();
        })
    })
}

/// `setInterval(callback, ms)`: run `callback` every `ms` milliseconds until cleared.
pub fn set_interval(ms: u64, mut callback: impl FnMut() + 'static) -> Timer {
    let timers = TIMERS.handle();
    register(move |id| {
        spawn_detached(async move {
            // Like the browser: an interval under a millisecond would spin.
            let period = Duration::from_millis(ms.max(1));
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if !timers.live.borrow().contains_key(&id) {
                    break;
                }
                // A tick that fails does not end the ones after it.
                if let Err(panic) = catch_panic(&mut callback) {
                    uncaught(panic);
                }
            }
        })
    })
}

/// `clearTimeout(timer)`. Accepts a `Timer` or an `Option<Timer>` (`clearTimeout(undefined)` did nothing). Clearing a
/// timer that already fired or was cleared is harmless.
pub fn clear_timeout(timer: impl Into<Option<Timer>>) {
    let Some(Timer(id)) = timer.into() else {
        return;
    };
    let entry = TIMERS.with(|timers| timers.live.borrow_mut().remove(&id));
    if let Some(entry) = entry {
        // A timer may be cleared from outside its window's runtime (a drop at shutdown).
        let _guard = RuntimeGuard::new(entry.runtime);
        entry.task.cancel();
    }
}

/// `clearInterval(timer)`.
pub fn clear_interval(timer: impl Into<Option<Timer>>) {
    clear_timeout(timer)
}

/// `queueMicrotask(f)` / `Promise.resolve().then(f)`: run `f` once the current handler has returned, before any
/// timer that is due later.
pub fn queue_microtask(callback: impl FnOnce() + 'static) {
    spawn_detached(async move { callback() });
}

struct Clock {
    /// Wall-clock milliseconds at `started`.
    epoch_ms: Cell<i64>,
    started: Cell<tokio::time::Instant>,
}

static CLOCK: WindowLocal<Clock> = WindowLocal::new(|| Clock {
    epoch_ms: Cell::new(chrono::Utc::now().timestamp_millis()),
    started: Cell::new(tokio::time::Instant::now()),
});

/// `Date.now()`: milliseconds since the Unix epoch. It advances with tokio's clock, so a test with a paused clock
/// moves it with `tokio::time::advance` (and sets it with [`set_system_time`]).
pub fn date_now() -> i64 {
    CLOCK.with(|clock| {
        let elapsed = tokio::time::Instant::now().saturating_duration_since(clock.started.get());
        clock.epoch_ms.get() + elapsed.as_millis() as i64
    })
}

/// `vi.setSystemTime(ms)`: make [`date_now`] answer `epoch_ms` from now on (tests).
pub fn set_system_time(epoch_ms: i64) {
    CLOCK.with(|clock| {
        clock.epoch_ms.set(epoch_ms);
        clock.started.set(tokio::time::Instant::now());
    })
}

static PERFORMANCE_ORIGIN: WindowLocal<tokio::time::Instant> =
    WindowLocal::new(tokio::time::Instant::now);

/// `performance.now()`: milliseconds since this window's first use of the clock, with a fraction.
pub fn performance_now() -> f64 {
    let origin = *PERFORMANCE_ORIGIN.handle();
    tokio::time::Instant::now()
        .saturating_duration_since(origin)
        .as_secs_f64()
        * 1000.0
}

#[cfg(test)]
mod tests {
    use dioxus::prelude::*;

    use super::*;
    use crate::react::{use_effect_with, use_mount};
    use crate::testing::{advance, settle, ui_test, ui_test_with_root};

    #[derive(Default)]
    struct CommitTest {
        open: Cell<Option<Signal<bool>>>,
        /// Whether the root's effect starts a timer of its own.
        timer_in_effect: Cell<bool>,
        events: RefCell<Vec<&'static str>>,
    }

    static COMMIT_TEST: WindowLocal<CommitTest> = WindowLocal::new(CommitTest::default);

    fn happened(event: &'static str) {
        COMMIT_TEST.with(|test| test.events.borrow_mut().push(event));
    }

    fn events() -> Vec<&'static str> {
        COMMIT_TEST.with(|test| std::mem::take(&mut *test.events.borrow_mut()))
    }

    #[component]
    fn Row() -> Element {
        use_mount(|| happened("row mounted"));
        rsx! {}
    }

    /// Shows a row when `open` is set. Its own effect, which runs before the row's, asks for another render: Dioxus does
    /// that render before it runs the row's effect.
    fn commit_root() -> Element {
        let open = use_signal(|| false);
        let renders = use_signal(|| 0);
        use_hook(|| COMMIT_TEST.with(|test| test.open.set(Some(open))));
        use_effect_with(open(), move |open| {
            if !*open {
                return;
            }
            let mut renders = renders;
            renders += 1;
            happened("root effect");
            if COMMIT_TEST.with(|test| test.timer_in_effect.get()) {
                set_timeout(0, || happened("timeout"));
            }
        });
        rsx! {
            "{renders}"
            if open() {
                Row {}
            }
        }
    }

    fn open_row() {
        let mut open = COMMIT_TEST
            .with(|test| test.open.get())
            .expect("the root rendered");
        open.set(true);
    }

    #[test]
    fn a_zero_timeout_of_a_press_runs_after_the_effects_of_the_render_it_caused() {
        ui_test_with_root(commit_root, async {
            settle().await;
            open_row();
            set_timeout(0, || happened("timeout"));
            assert!(events().is_empty());
            advance(5).await;
            assert_eq!(events(), ["root effect", "row mounted", "timeout"]);
        });
    }

    #[test]
    fn a_zero_timeout_of_an_effect_runs_after_the_other_effects_of_the_same_commit() {
        ui_test_with_root(commit_root, async {
            settle().await;
            COMMIT_TEST.with(|test| test.timer_in_effect.set(true));
            open_row();
            advance(5).await;
            assert_eq!(events(), ["root effect", "row mounted", "timeout"]);
        });
    }

    #[test]
    fn zero_timeouts_keep_their_order_and_can_be_cleared() {
        ui_test(async {
            let log = Rc::new(RefCell::new(Vec::new()));
            let start = |name: &'static str| {
                let log = log.clone();
                set_timeout(0, move || log.borrow_mut().push(name))
            };
            start("a");
            let cleared = start("b");
            start("c");
            clear_timeout(cleared);
            assert!(log.borrow().is_empty());
            advance(1).await;
            assert_eq!(*log.borrow(), ["a", "c"]);
        });
    }

    /// Run a test that never returned before its fix: the loop is inside Dioxus, so only another thread can tell.
    fn must_return(test: fn()) {
        let (done, returned) = std::sync::mpsc::channel();
        let run = std::thread::spawn(move || {
            test();
            let _ = done.send(());
        });
        match returned.recv_timeout(Duration::from_secs(10)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the window's thread hangs: its work never ends")
            }
            // Done, or it panicked: shown here.
            _ => run.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        }
    }

    // vendor/dioxus-core: a cancelled task that was due next left an empty entry, on which Dioxus looped for ever.
    #[test]
    fn a_timer_may_clear_one_that_is_due_with_it() {
        must_return(|| {
            ui_test(async {
                let timers = Rc::new([Cell::new(None::<Timer>), Cell::new(None)]);
                let fired = Rc::new(Cell::new(0));
                for own in 0..2 {
                    let (others, fired) = (timers.clone(), fired.clone());
                    timers[own].set(Some(set_timeout(10, move || {
                        fired.set(fired.get() + 1);
                        clear_timeout(others[1 - own].get());
                    })));
                }
                sleep_ms(50).await;
                assert_eq!(fired.get(), 1);
            });
        });
    }

    /// What a page does when its game changes twice at once: the second change clears the zero timeout of the first.
    #[test]
    fn an_effect_may_cancel_a_task_that_an_effect_before_it_woke() {
        static CANCEL: WindowLocal<Cell<Option<Task>>> = WindowLocal::new(|| Cell::new(None));
        #[component]
        fn Child() -> Element {
            let mut go = use_signal(|| false);
            use_hook(|| {
                dioxus::prelude::spawn(async move {
                    sleep_ms(10).await;
                    go.set(true);
                })
            });
            use_effect_with(go(), |go| {
                if let Some(task) = CANCEL.get().filter(|_| *go) {
                    task.cancel();
                }
            });
            rsx! {}
        }
        fn root() -> Element {
            use_hook(|| {
                let (wake, woken) = oneshot::channel::<()>();
                CANCEL.set(Some(spawn_detached(async move {
                    let _ = woken.await;
                })));
                spawn_detached(async move {
                    sleep_ms(10).await;
                    in_root_scope(|| {
                        dioxus::core::queue_effect(move || {
                            let _ = wake.send(());
                        });
                    });
                });
            });
            rsx! {
                Child {}
            }
        }
        must_return(|| ui_test_with_root(root, sleep_ms(50)));
    }

    #[test]
    fn a_timeout_fires_once_and_can_be_cleared() {
        ui_test(async {
            let fired = Rc::new(Cell::new(0));
            let a = {
                let fired = fired.clone();
                set_timeout(100, move || fired.set(fired.get() + 1))
            };
            let b = {
                let fired = fired.clone();
                set_timeout(100, move || fired.set(fired.get() + 10))
            };
            clear_timeout(b);
            sleep_ms(99).await;
            assert_eq!(fired.get(), 0);
            sleep_ms(2).await;
            assert_eq!(fired.get(), 1);
            // Cleared after it fired, and an absent timer: both harmless.
            clear_timeout(a);
            clear_timeout(None);
        });
    }

    // The panic hook asks both: a guarded task's panic, and a component's, end nothing.
    #[test]
    fn tasks_and_timers_are_guarded_and_only_a_render_counts_as_one() {
        ui_test(async {
            let marked = Rc::new(RefCell::new(Vec::new()));
            let note = |name: &'static str| {
                let marked = marked.clone();
                move || {
                    marked
                        .borrow_mut()
                        .push((name, playout_shared::panics::is_caught()))
                }
            };
            let (task, timeout, tick) = (note("task"), note("timeout"), note("tick"));
            spawn_detached(async move { task() });
            sleep_ms(5).await;
            set_timeout(10, timeout);
            let timer = set_interval(20, tick);
            sleep_ms(25).await;
            clear_interval(timer);
            assert_eq!(
                *marked.borrow(),
                vec![("task", true), ("timeout", true), ("tick", true)]
            );
            assert!(!is_rendering());
        });
    }

    #[test]
    fn an_interval_repeats_until_cleared() {
        ui_test(async {
            let fired = Rc::new(Cell::new(0));
            let timer = {
                let fired = fired.clone();
                set_interval(50, move || fired.set(fired.get() + 1))
            };
            sleep_ms(175).await;
            assert_eq!(fired.get(), 3);
            clear_interval(timer);
            sleep_ms(200).await;
            assert_eq!(fired.get(), 3);
        });
    }

    #[test]
    fn the_clocks_follow_the_paused_clock() {
        ui_test(async {
            set_system_time(1_000_000);
            let before = performance_now();
            sleep_ms(250).await;
            assert_eq!(date_now(), 1_000_250);
            assert!((performance_now() - before - 250.0).abs() < 1.0);
        });
    }
}
