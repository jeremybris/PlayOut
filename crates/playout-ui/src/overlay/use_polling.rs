//! A task repeated while something is shown: the port of overlay/usePolling.ts.

use dioxus::prelude::*;

use crate::react::{cleanup, no_cleanup, use_effect_with, use_latest};
use crate::rt;

/// Run `task` now and every `interval_ms` while `enabled` (the overlay is open and the part that shows the data is
/// visible). Stops as soon as `enabled` turns false, so a closed overlay polls nothing.
///
/// An async task is started by `task` itself: `move || { rt::spawn_detached(STORE.refresh()); }`.
pub fn use_polling(task: impl FnMut() + 'static, interval_ms: u64, enabled: bool) {
    let mut latest = use_latest(Box::new(task) as Box<dyn FnMut()>);
    use_effect_with((interval_ms, enabled), move |&(interval_ms, enabled)| {
        if !enabled {
            return no_cleanup();
        }
        let mut run = move || {
            let mut task = latest.write();
            (*task)();
        };
        run();
        let timer = rt::set_interval(interval_ms, run);
        cleanup(move || rt::clear_interval(timer))
    });
}
