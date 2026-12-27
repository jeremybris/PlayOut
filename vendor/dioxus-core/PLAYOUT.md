# dioxus-core 0.7.10 with one fix

From crates.io, unchanged except for the two places marked `PlayOut:`.

Cancelling a task that was woken but not run yet left its scope in `Runtime::dirty_tasks` with an empty queue.
`VirtualDom::poll_tasks` repeats while that set has entries, and `pop_task` gave nothing for an empty one without removing
it: the window's thread looped for ever ("not responding"). `pop_task` (scheduler.rs) and `remove_task` (tasks.rs) now
drop such an entry.

Tests: `a_timer_may_clear_one_that_is_due_with_it` and `an_effect_may_cancel_a_task_that_an_effect_before_it_woke` in
`crates/playout-ui/src/rt.rs`. When Dioxus is updated: remove this folder and its `[patch.crates-io]` entry, and keep the
copy only if those tests hang.
