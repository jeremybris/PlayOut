//! The port of changeCoalescer.test.ts.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::change_coalescer::{create_change_coalescer, ChangeCoalescer, ChangeCoalescerOptions};
use crate::testing::{advance, ui_test};

struct Harness {
    coalescer: ChangeCoalescer,
    games: Rc<RefCell<Vec<Vec<String>>>>,
    all: Rc<Cell<u32>>,
}

impl Harness {
    fn new(limit: usize) -> Self {
        let games = Rc::new(RefCell::new(Vec::new()));
        let all = Rc::new(Cell::new(0));
        let coalescer = create_change_coalescer(ChangeCoalescerOptions {
            min_ms: Some(150),
            max_ms: Some(500),
            limit: Some(limit),
            on_games: {
                let games = games.clone();
                Rc::new(move |ids| games.borrow_mut().push(ids))
            },
            on_all: {
                let all = all.clone();
                Rc::new(move || all.set(all.get() + 1))
            },
            ..Default::default()
        });
        Self {
            coalescer,
            games,
            all,
        }
    }

    fn note(&self, ids: &[&str]) {
        self.coalescer.note(Some(&strings(ids)));
    }

    fn games(&self) -> Vec<Vec<String>> {
        self.games.borrow().clone()
    }
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

#[test]
fn fires_once_150_ms_after_the_last_event_of_a_short_burst_with_the_union_of_ids() {
    ui_test(async {
        let h = Harness::new(50);
        h.note(&["a"]);
        advance(100).await;
        h.note(&["b", "a"]);
        advance(149).await;
        assert!(h.games().is_empty());
        advance(1).await;
        assert_eq!(h.games(), vec![strings(&["a", "b"])]);
    });
}

#[test]
fn does_not_wait_for_the_end_of_a_stream_of_events_refreshes_every_500_ms_at_the_latest() {
    ui_test(async {
        let h = Harness::new(50);
        // One event every 100 ms for 2 s: a plain trailing debounce would never fire.
        for i in 0..20 {
            h.note(&[&format!("g{i}")]);
            advance(100).await;
        }
        assert!(h.games().len() >= 3);
        let seen = h.games().concat();
        let expected: Vec<String> = (0..20).map(|i| format!("g{i}")).collect();
        assert_eq!(seen, expected[..seen.len()]);
        advance(500).await;
        assert_eq!(h.games().concat().len(), 20);
    });
}

#[test]
fn refreshes_everything_for_an_event_without_ids_or_for_more_ids_than_the_limit() {
    ui_test(async {
        let h = Harness::new(3);
        h.note(&["a"]);
        h.coalescer.note(None);
        advance(150).await;
        assert_eq!(h.all.get(), 1);
        assert!(h.games().is_empty());
        h.note(&["a", "b", "c", "d"]);
        advance(150).await;
        assert_eq!(h.all.get(), 2);
        h.note(&["a", "b", "c"]);
        advance(150).await;
        assert_eq!(h.games(), vec![strings(&["a", "b", "c"])]);
    });
}
