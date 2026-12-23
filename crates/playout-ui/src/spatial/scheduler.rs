//! `Scheduler.ts` of the core: a simple way to queue and execute tasks in a strict sequence.
//!
//! - Regular tasks are run one after another; if a new task is scheduled before the current one starts, it
//!   replaces the pending next task.
//! - Priority tasks are added to a separate queue and will be executed before any remaining regular tasks.
//!
//! The original started promises; a Rust future does nothing until it is polled, so [`Scheduler::schedule`] and
//! [`Scheduler::schedule_priority`] hand the future to run back to the caller (the engine starts it with its own
//! `start`, tests with an executor). `None` means the task was queued behind the running one.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use futures::future::LocalBoxFuture;

/// A task: called when its turn comes, it answers the future that does the work.
pub(crate) type Task = Box<dyn FnOnce() -> LocalBoxFuture<'static, ()>>;

#[derive(Default)]
pub(crate) struct Scheduler {
    /// `currentTask !== undefined`.
    has_current_task: Cell<bool>,
    next_task: RefCell<Option<Task>>,
    next_priority_tasks: RefCell<Vec<Task>>,
}

impl Scheduler {
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    pub(crate) fn has_current_task(&self) -> bool {
        self.has_current_task.get()
    }

    /// `tick()`: run the current task, then the priority tasks that queued up meanwhile (all together), then the
    /// next regular task, until nothing is left.
    async fn tick(self: Rc<Self>, first: Task) {
        let mut current = first();
        loop {
            current.await;
            let priority = std::mem::take(&mut *self.next_priority_tasks.borrow_mut());
            if !priority.is_empty() {
                // `nextPriorityTasks.map((task) => task())` then `Promise.all`: started in order, awaited together.
                let started: Vec<LocalBoxFuture<'static, ()>> = priority.into_iter().map(|task| task()).collect();
                current = Box::pin(async move {
                    futures::future::join_all(started).await;
                });
                continue;
            }
            let next = self.next_task.borrow_mut().take();
            match next {
                Some(task) => current = task(),
                None => {
                    self.has_current_task.set(false);
                    return;
                }
            }
        }
    }

    /// `schedule(task)`: run `task` now when nothing is running (the future to start is returned); otherwise it
    /// becomes the next task, replacing one that was already waiting.
    pub(crate) fn schedule(self: &Rc<Self>, task: Task) -> Option<LocalBoxFuture<'static, ()>> {
        if self.has_current_task.get() {
            *self.next_task.borrow_mut() = Some(task);
            None
        } else {
            self.has_current_task.set(true);
            Some(Box::pin(self.clone().tick(task)))
        }
    }

    /// `schedulePriority(task)`: run `task` now when nothing is running (the future to start is returned; it does
    /// not become the current task); otherwise queue it to run right after the current one.
    pub(crate) fn schedule_priority(&self, task: Task) -> Option<LocalBoxFuture<'static, ()>> {
        if self.has_current_task.get() {
            self.next_priority_tasks.borrow_mut().push(task);
            None
        } else {
            Some(task())
        }
    }
}

/// What `await` did to an async function in JavaScript even when the awaited promise was already settled: the rest
/// runs later, not inside the caller.
pub(crate) fn hop() -> Hop {
    Hop { yielded: false }
}

pub(crate) struct Hop {
    yielded: bool,
}

impl Future for Hop {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::oneshot;
    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;

    type Log = Rc<RefCell<Vec<String>>>;

    /// A task that logs when it starts, waits for `gate`, and logs when it ends.
    fn task(log: &Log, name: &'static str, gate: Option<oneshot::Receiver<()>>) -> Task {
        let log = log.clone();
        Box::new(move || {
            log.borrow_mut().push(format!("start {name}"));
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                log.borrow_mut().push(format!("end {name}"));
            })
        })
    }

    fn run(pool: &mut LocalPool, future: Option<LocalBoxFuture<'static, ()>>) {
        if let Some(future) = future {
            pool.spawner().spawn_local(future).expect("spawn");
        }
        pool.run_until_stalled();
    }

    #[test]
    fn a_priority_task_runs_at_once_when_nothing_is_running() {
        let mut pool = LocalPool::new();
        let log: Log = Default::default();
        let scheduler = Scheduler::new();
        let future = scheduler.schedule_priority(task(&log, "a", None));
        assert!(future.is_some());
        // It never became the current task: the next one runs at once too.
        assert!(!scheduler.has_current_task());
        run(&mut pool, future);
        assert_eq!(*log.borrow(), vec!["start a", "end a"]);
    }

    #[test]
    fn a_regular_task_replaces_the_one_that_was_waiting() {
        let mut pool = LocalPool::new();
        let log: Log = Default::default();
        let scheduler = Scheduler::new();
        let (open, gate) = oneshot::channel();

        let first = scheduler.schedule(task(&log, "first", Some(gate)));
        run(&mut pool, first);
        assert!(scheduler.has_current_task());
        assert!(scheduler.schedule(task(&log, "dropped", None)).is_none());
        assert!(scheduler.schedule(task(&log, "second", None)).is_none());
        assert_eq!(*log.borrow(), vec!["start first"]);

        open.send(()).expect("open");
        pool.run_until_stalled();
        assert_eq!(
            *log.borrow(),
            vec!["start first", "end first", "start second", "end second"]
        );
        assert!(!scheduler.has_current_task());
    }

    #[test]
    fn priority_tasks_run_together_before_the_next_regular_task() {
        let mut pool = LocalPool::new();
        let log: Log = Default::default();
        let scheduler = Scheduler::new();
        let (open, gate) = oneshot::channel();
        let (open_p1, gate_p1) = oneshot::channel();

        let first = scheduler.schedule(task(&log, "first", Some(gate)));
        run(&mut pool, first);
        assert!(scheduler.schedule(task(&log, "regular", None)).is_none());
        assert!(scheduler.schedule_priority(task(&log, "p1", Some(gate_p1))).is_none());
        assert!(scheduler.schedule_priority(task(&log, "p2", None)).is_none());

        open.send(()).expect("open");
        pool.run_until_stalled();
        // Both priority tasks were started; the regular one waits for all of them.
        assert_eq!(
            *log.borrow(),
            vec!["start first", "end first", "start p1", "start p2", "end p2"]
        );
        assert!(scheduler.has_current_task());

        open_p1.send(()).expect("open p1");
        pool.run_until_stalled();
        assert_eq!(
            *log.borrow(),
            vec![
                "start first",
                "end first",
                "start p1",
                "start p2",
                "end p2",
                "end p1",
                "start regular",
                "end regular"
            ]
        );
        assert!(!scheduler.has_current_task());
    }

    #[test]
    fn a_hop_is_pending_once() {
        let mut pool = LocalPool::new();
        let done = Rc::new(Cell::new(false));
        {
            let done = done.clone();
            pool.spawner()
                .spawn_local(async move {
                    hop().await;
                    done.set(true);
                })
                .expect("spawn");
        }
        assert!(!done.get());
        pool.run_until_stalled();
        assert!(done.get());
    }
}
