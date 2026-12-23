//! Looks up missing HowLongToBeat times while they are sorted by: the port of hooks/useHltbTimesRefresh.ts.

use crate::api::client::api;
use crate::react::*;
use crate::rt;

/// How often the missing times are asked for again while the H.L.T.B. sort stays shown.
pub const HLTB_TIMES_REFRESH_MS: u64 = 30 * 60 * 1000;

/// While `shown` (the Library shows the H.L.T.B. sort, on any tab), ask the core to look up the HowLongToBeat times of
/// the games that have none yet (scrapers/metadata_service refresh_hltb_times): when it becomes shown (the sort
/// picked, or the Library opened with it) and every 30 minutes after. The core skips games with times and games HLTB
/// had no match for within the month, runs one pass at a time and stops while HLTB is paused, so asking again is cheap;
/// the games arrive as 'library:changed' batches and the grid re-sorts by itself, and 'hltb:progress' drives the
/// header's "Looking up H.L.T.B. times" line. When it stops being shown, the core is told to stop (stop_hltb_times):
/// lookups run only while the sort is shown.
pub fn use_hltb_times_refresh(shown: bool) {
    use_hltb_times_refresh_with(shown, refresh_hltb_times, stop_hltb_times);
}

fn refresh_hltb_times() {
    rt::spawn_detached(async {
        if let Err(err) = api().refresh_hltb_times().await {
            tracing::warn!("[playout:hltb-times] refreshHltbTimes failed: {err}");
        }
    });
}

fn stop_hltb_times() {
    rt::spawn_detached(async {
        if let Err(err) = api().stop_hltb_times().await {
            tracing::warn!("[playout:hltb-times] stopHltbTimes failed: {err}");
        }
    });
}

/// [`use_hltb_times_refresh`] with the two API calls it makes as arguments (what the test's mocked `api` was).
pub(super) fn use_hltb_times_refresh_with(shown: bool, refresh: fn(), stop: fn()) {
    use_effect_with(shown, move |shown| {
        if !*shown {
            return no_cleanup();
        }
        refresh();
        let timer = rt::set_interval(HLTB_TIMES_REFRESH_MS, refresh);
        cleanup(move || {
            rt::clear_interval(timer);
            // No longer shown (another sort, a tab's settings, another screen): the core stops after the lookup in
            // progress.
            stop();
        })
    });
}
