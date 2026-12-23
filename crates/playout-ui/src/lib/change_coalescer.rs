//! Coalesces the core's `library:changed` events into refreshes (state/library.rs). A trailing debounce alone never
//! fires while events keep coming (the art pipeline emits one every 250 ms for minutes), so this is a debounce with a
//! maximum wait: a refresh goes out `min_ms` after the last event, and no later than `max_ms` after the first unhandled
//! one. Events that name a few games refresh only those games (`on_games`); an event without ids, or more ids than
//! `limit` since the last refresh, refreshes the whole snapshot (`on_all`). The port of lib/changeCoalescer.ts.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use indexmap::IndexSet;

use crate::rt::{self, Timer};

/// What `set_timer` answers and `clear_timer` takes back.
pub type TimerHandle = Rc<dyn Any>;

#[derive(Clone)]
pub struct ChangeCoalescerOptions {
    /// Quiet time after the last event before a refresh (default 150 ms).
    pub min_ms: Option<u64>,
    /// Longest an event waits for its refresh (default 500 ms).
    pub max_ms: Option<u64>,
    /// Up to this many distinct game ids are fetched one by one; more than that is a full refresh (default 50).
    pub limit: Option<usize>,
    pub on_games: Rc<dyn Fn(Vec<String>)>,
    pub on_all: Rc<dyn Fn()>,
    pub now: Option<Rc<dyn Fn() -> i64>>,
    pub set_timer: Option<Rc<dyn Fn(Box<dyn FnOnce()>, u64) -> TimerHandle>>,
    pub clear_timer: Option<Rc<dyn Fn(TimerHandle)>>,
}

impl Default for ChangeCoalescerOptions {
    /// The defaults, with callbacks that do nothing (for `..Default::default()`).
    fn default() -> Self {
        Self {
            min_ms: None,
            max_ms: None,
            limit: None,
            on_games: Rc::new(|_| {}),
            on_all: Rc::new(|| {}),
            now: None,
            set_timer: None,
            clear_timer: None,
        }
    }
}

#[derive(Default)]
struct Pending {
    ids: IndexSet<String>,
    all: bool,
    first_at: Option<i64>,
    timer: Option<TimerHandle>,
}

struct Inner {
    min_ms: i64,
    max_ms: i64,
    limit: usize,
    on_games: Rc<dyn Fn(Vec<String>)>,
    on_all: Rc<dyn Fn()>,
    now: Rc<dyn Fn() -> i64>,
    set_timer: Rc<dyn Fn(Box<dyn FnOnce()>, u64) -> TimerHandle>,
    clear_timer: Rc<dyn Fn(TimerHandle)>,
    pending: RefCell<Pending>,
}

/// The coalescer: cheap to clone, every clone is the same one.
#[derive(Clone)]
pub struct ChangeCoalescer {
    inner: Rc<Inner>,
}

pub fn create_change_coalescer(options: ChangeCoalescerOptions) -> ChangeCoalescer {
    ChangeCoalescer {
        inner: Rc::new(Inner {
            min_ms: options.min_ms.unwrap_or(150) as i64,
            max_ms: options.max_ms.unwrap_or(500) as i64,
            limit: options.limit.unwrap_or(50),
            on_games: options.on_games,
            on_all: options.on_all,
            now: options.now.unwrap_or_else(|| Rc::new(rt::date_now)),
            set_timer: options.set_timer.unwrap_or_else(|| {
                Rc::new(|callback, ms| Rc::new(rt::set_timeout(ms, callback)) as TimerHandle)
            }),
            clear_timer: options.clear_timer.unwrap_or_else(|| {
                Rc::new(|handle| rt::clear_timeout(handle.downcast_ref::<Timer>().copied()))
            }),
            pending: RefCell::default(),
        }),
    }
}

impl ChangeCoalescer {
    /// One `library:changed`; `game_ids` `None` means "anything may have changed".
    pub fn note(&self, game_ids: Option<&[String]>) {
        let inner = &self.inner;
        let t = (inner.now)();
        let (first_at, timer) = {
            let mut pending = inner.pending.borrow_mut();
            let first_at = *pending.first_at.get_or_insert(t);
            match game_ids {
                None => pending.all = true,
                Some(ids) => pending.ids.extend(ids.iter().cloned()),
            }
            (first_at, pending.timer.take())
        };
        if let Some(timer) = timer {
            (inner.clear_timer)(timer);
        }
        let delay = inner.min_ms.min(first_at + inner.max_ms - t).max(0);
        let coalescer = self.clone();
        let timer = (inner.set_timer)(Box::new(move || coalescer.flush()), delay as u64);
        inner.pending.borrow_mut().timer = Some(timer);
    }

    /// Fire now whatever is pending (tests, teardown).
    pub fn flush(&self) {
        let inner = &self.inner;
        let timer = inner.pending.borrow_mut().timer.take();
        if let Some(timer) = timer {
            (inner.clear_timer)(timer);
        }
        // Taken out before the callbacks run: they may note the next event.
        let pending = {
            let mut pending = inner.pending.borrow_mut();
            if pending.first_at.is_none() {
                return;
            }
            std::mem::take(&mut *pending)
        };
        if pending.all || pending.ids.len() > inner.limit {
            (inner.on_all)();
        } else if !pending.ids.is_empty() {
            (inner.on_games)(pending.ids.into_iter().collect());
        }
    }
}
