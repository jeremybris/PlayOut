//! PlayOut's install queue (ARCHITECTURE.md §4.8 "Install queue"): one game downloads at a time, whatever the store,
//! and ROM downloads from another PC wait their turn too. The core owns the order; this mirrors it, filled by
//! get_install_queue() when a window loads and replaced by every 'installs:queue' event (the active entry first). The
//! active entry's progress stays in state/installs.rs (store) or state/streaming.rs (host ROM). The port of
//! state/installQueue.ts.
//!
//! Importing the module subscribed to 'installs:queue': [`init`].

use std::cell::Cell;

use icu_locale_core::Locale;
use icu_plurals::{PluralCategory, PluralRuleType, PluralRules, PluralRulesOptions};
use playout_shared::api::ApiError;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntryState, InstallState,
    PlayOutEvent, PlayOutEventName,
};

use super::installs::INSTALLS_STORE;
use super::ui::{ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{current_language, t, tv};
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::lib::streaming::ProgressView;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("install-queue");

#[derive(Debug, Clone, Default)]
pub struct InstallQueueState {
    pub entries: Shared<Vec<InstallQueueEntry>>,
}

pub static INSTALL_QUEUE_STORE: StoreApi<InstallQueueState> = create(InstallQueueState::default);

/// `useInstallQueueStore(selector)`.
pub fn use_install_queue_store<S: PartialEq + 'static>(
    selector: impl Fn(&InstallQueueState) -> S + 'static,
) -> S {
    INSTALL_QUEUE_STORE.use_select(selector)
}

/// The toast of a call that failed: main's own words, else the text of `fallback`.
fn toast_failure(err: &ApiError, fallback: &str) {
    let message = ipc_error_message(err);
    let text = if message.is_empty() {
        t(fallback)
    } else {
        message
    };
    UI_STORE.toast(&text, Some(ToastKind::Error), None);
}

impl StoreApi<InstallQueueState> {
    pub async fn refresh(&'static self) {
        match api().get_install_queue().await {
            Ok(entries) => self.set_state(|s| s.entries = Shared::new(entries)),
            Err(err) => LOG.error(format_args!("getInstallQueue failed: {err}")),
        }
    }

    /// Take a game out of the queue: a waiting one just leaves it; the active one stops (a host ROM's download is
    /// cancelled, a store install stops being tracked while the store may keep downloading) and the next one starts.
    pub async fn remove(&'static self, game_id: &str) {
        let entry = entry_of(&self.get_state().entries, game_id).cloned();
        // Read before the call: the 'installs:queue' event it sends (which arrives before its answer) already drops
        // the bar of the store install it stopped, and the toast must still know whether that one was downloading.
        let progress = INSTALLS_STORE.with(|s| s.installs.get(game_id).map(|p| p.state));
        if let Err(err) = api().remove_from_install_queue(game_id).await {
            LOG.error(format_args!("removeFromInstallQueue failed: {err}"));
            toast_failure(&err, "state.queue.changeFailed");
            return;
        }
        let Some(entry) = entry.filter(|entry| {
            entry.state == InstallQueueEntryState::Active
                && entry.kind == InstallQueueEntryKind::Store
        }) else {
            return;
        };
        // Like the play menu's Cancel tracking: the progress bar goes, and the store may well keep downloading. One
        // that never reported progress ("Starting…") was only handed to the store: nothing is known to be downloading.
        INSTALLS_STORE.remove(game_id);
        let text = if queue_starting(Some(0), progress.as_ref().map(InstallState::as_str)) {
            tv(
                "state.queue.cancelled",
                translate_vars! { "title" => entry.title },
            )
        } else {
            tv(
                "state.queue.stoppedTracking",
                translate_vars! { "title" => entry.title, "store" => entry.from },
            )
        };
        UI_STORE.toast(&text, None, None);
    }

    /// Move a waiting game one place earlier (-1) or later (1).
    ///
    /// PORT-NOTE: `move`, which is a keyword in Rust.
    pub async fn move_(&'static self, game_id: &str, delta: i32) {
        if let Err(err) = api().move_in_install_queue(game_id, delta).await {
            LOG.error(format_args!("moveInInstallQueue failed: {err}"));
            toast_failure(&err, "state.queue.changeFailed");
        }
    }

    /// Pause one game (`None`: every game). A waiting one keeps its place but is skipped; a ROM download from another
    /// PC stops, keeps what it has and waits paused, and the next game starts. A store install PlayOut cannot pause:
    /// it stays the active download, marked paused, and the store's downloads page opens (a toast says to pause it
    /// there).
    pub async fn pause(&'static self, game_id: Option<&str>) {
        // Read before the call: its 'installs:queue' event arrives first and already marks them paused.
        let stores: Vec<InstallQueueEntry> = self
            .get_state()
            .entries
            .iter()
            .filter(|e| {
                game_id.is_none_or(|id| e.game_id == id)
                    && e.state == InstallQueueEntryState::Active
                    && e.kind == InstallQueueEntryKind::Store
                    && !is_paused(e)
            })
            .cloned()
            .collect();
        if let Err(err) = api().pause_install(game_id).await {
            LOG.error(format_args!("pauseInstall failed: {err}"));
            toast_failure(&err, "state.queue.pauseFailed");
            return;
        }
        for entry in &stores {
            UI_STORE.toast(&store_pause_toast_text(entry), None, None);
        }
    }

    /// Resume one paused game (`None`: every one): it downloads in its turn (now, when nothing else does).
    pub async fn resume(&'static self, game_id: Option<&str>) {
        if let Err(err) = api().resume_install(game_id).await {
            LOG.error(format_args!("resumeInstall failed: {err}"));
            toast_failure(&err, "state.queue.resumeFailed");
        }
    }
}

/// What importing the module did: the store mirrors 'installs:queue'. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::InstallsQueue, |event| {
        let PlayOutEvent::InstallsQueue(entries) = event else {
            return;
        };
        // A store install taken out of the queue while it ran (from the other window: the overlay's Downloads tab or
        // the main window's quick panel) ends with no final 'install:progress': its bar goes here too. One that ended
        // on its own sent done / failed first, and that stays for the panel's Play or Retry.
        let state = INSTALL_QUEUE_STORE.get_state();
        let before = active_queue_entry(&state.entries);
        INSTALL_QUEUE_STORE.set_state(|s| s.entries = Shared::new(entries.clone()));
        let Some(before) = before.filter(|before| {
            before.kind == InstallQueueEntryKind::Store
                && entry_of(entries, &before.game_id).is_none()
        }) else {
            return;
        };
        let running = INSTALLS_STORE.with(|s| {
            s.installs.get(&before.game_id).is_some_and(|progress| {
                progress.state != InstallState::Done && progress.state != InstallState::Failed
            })
        });
        if running {
            INSTALLS_STORE.remove(&before.game_id);
        }
    });
}

/// A game's entry, whatever its state.
fn entry_of<'a>(entries: &'a [InstallQueueEntry], game_id: &str) -> Option<&'a InstallQueueEntry> {
    entries.iter().find(|e| e.game_id == game_id)
}

fn is_paused(entry: &InstallQueueEntry) -> bool {
    entry.paused.unwrap_or(false)
}

/// The id a hook got, when it is one.
fn given(game_id: Option<&str>) -> Option<String> {
    game_id.filter(|id| !id.is_empty()).map(str::to_string)
}

/// Hook: the whole queue, the active entry first.
pub fn use_install_queue() -> Shared<Vec<InstallQueueEntry>> {
    use_install_queue_store(|s| s.entries.clone())
}

/// A game's place in the queue: 0 while it downloads, 1 for the next one, and so on; `None` when not queued.
/// `installed_here` (default false): the game is installed on this PC (a local game, never a host's): it counts as not
/// queued whatever the queue says, so it never loses Play to a queue entry that has not caught up yet.
pub fn queue_position(
    entries: &[InstallQueueEntry],
    game_id: &str,
    installed_here: Option<bool>,
) -> Option<i64> {
    if installed_here.unwrap_or(false) {
        return None;
    }
    let mut waiting = 0;
    for entry in entries {
        if entry.state == InstallQueueEntryState::Active {
            if entry.game_id == game_id {
                return Some(0);
            }
            continue;
        }
        waiting += 1;
        if entry.game_id == game_id {
            return Some(waiting);
        }
    }
    None
}

/// Hook: queue_position of one game (re-renders only when that number changes).
pub fn use_queue_position(game_id: Option<&str>, installed_here: Option<bool>) -> Option<i64> {
    let game_id = given(game_id);
    use_install_queue_store(move |s| {
        game_id
            .as_ref()
            .and_then(|id| queue_position(&s.entries, id, installed_here))
    })
}

/// True for a game installed on this PC (not a paired host's): the queue never takes its Play.
pub fn is_installed_here(game: Option<&Game>) -> bool {
    game.is_some_and(|game| game.installed && game.remote.is_none())
}

/// Why a queued game is held back (InstallQueueEntry.waiting_for), e.g. "Waiting for <host> to come back online".
pub fn queue_waiting_for(entries: &[InstallQueueEntry], game_id: &str) -> Option<String> {
    entries
        .iter()
        .find(|e| e.game_id == game_id && e.state == InstallQueueEntryState::Waiting)
        .and_then(|e| e.waiting_for.clone())
}

/// True for a game the user paused in the queue (InstallQueueEntry.paused).
pub fn queue_paused(entries: &[InstallQueueEntry], game_id: &str) -> bool {
    entries.iter().any(|e| e.game_id == game_id && is_paused(e))
}

/// Hook: queue_paused of one game.
pub fn use_queue_paused(game_id: Option<&str>) -> bool {
    let game_id = given(game_id);
    use_install_queue_store(move |s| {
        game_id
            .as_ref()
            .is_some_and(|id| queue_paused(&s.entries, id))
    })
}

/// Hook: one game's queue entry (`None` when not queued).
pub fn use_queue_entry(game_id: Option<&str>) -> Option<InstallQueueEntry> {
    let game_id = given(game_id);
    use_install_queue_store(move |s| {
        game_id
            .as_ref()
            .and_then(|id| entry_of(&s.entries, id))
            .cloned()
    })
}

/// True once every queued game is paused: the list offers "Resume all" rather than "Pause all".
pub fn queue_all_paused(entries: &[InstallQueueEntry]) -> bool {
    !entries.is_empty() && entries.iter().all(is_paused)
}

/// The note of a paused game: "Paused" (with the percent it reached, when known). The active store install, which
/// PlayOut cannot pause, adds where to pause it: "Paused · Pause it in Steam too".
pub fn queue_paused_text(entry: &InstallQueueEntry, percent: Option<f64>) -> String {
    // The store install PlayOut holds: the store may still be downloading (its bar keeps moving), so no "Paused at
    // N%"; short enough for the overlay's rows.
    if entry.kind == InstallQueueEntryKind::Store && entry.state == InstallQueueEntryState::Active {
        return tv(
            "state.queue.pausedStore",
            translate_vars! { "store" => &entry.from },
        );
    }
    match percent.filter(|percent| percent.is_finite()) {
        Some(percent) => tv(
            "state.queue.pausedAt",
            translate_vars! { "percent" => js_round(percent) },
        ),
        None => t("state.queue.paused"),
    }
}

/// The toast after pausing the store install that downloads now: PlayOut holds the queue, the store must pause too.
pub fn store_pause_toast_text(entry: &InstallQueueEntry) -> String {
    tv(
        "state.queue.storeKeepsDownloading",
        translate_vars! { "store" => &entry.from, "title" => &entry.title },
    )
}

/// Hook: queue_waiting_for of one game.
pub fn use_queue_waiting_for(game_id: Option<&str>) -> Option<String> {
    let game_id = given(game_id);
    use_install_queue_store(move |s| {
        game_id
            .as_ref()
            .and_then(|id| queue_waiting_for(&s.entries, id))
    })
}

/// The toast after asking for a host ROM's download, from the queue as the call left it (its 'installs:queue' event
/// arrives before the call's answer): downloading now, held back (its waiting_for, e.g. the host is offline), or
/// queued behind another game. A game the queue does not list (it ended at once) reads as started.
pub fn rom_download_toast_text(title: &str, game_id: &str, host_name: Option<&str>) -> String {
    let state = INSTALL_QUEUE_STORE.get_state();
    let entry = entry_of(&state.entries, game_id);
    let started = match host_name.filter(|name| !name.is_empty()) {
        Some(host) => tv(
            "state.queue.downloadingFrom",
            translate_vars! { "title" => title, "host" => host },
        ),
        None => tv(
            "state.queue.downloading",
            translate_vars! { "title" => title },
        ),
    };
    if let Some(entry) = entry {
        if entry.state == InstallQueueEntryState::Active {
            return started;
        }
        if let Some(waiting_for) = entry.waiting_for.as_ref().filter(|text| !text.is_empty()) {
            return waiting_for.clone();
        }
    }
    if entry.is_some() || queue_busy_with_other(game_id) {
        return queued_toast_text(title, game_id);
    }
    started
}

/// True for the game downloading now (queue position 0) while nothing has reported its progress yet: a store hand-off
/// before its first 'install:progress', or a ROM download from another PC that resumes after a restart (main waits up
/// to a minute for the host). Such a game shows "Starting…" with Stop tracking / Cancel download (the queue's
/// remove), never Install or Download. `progress` is the state of its tracked install or ROM download: one that ended
/// (failed, cancelled, or paused and then resumed) before the queue started it again counts as none; a done one is
/// progress (Play / "Adding…" follow).
///
/// PORT-NOTE: the original took anything with a `state` string; the two kinds of progress have an enum each here, so
/// their callers pass `state.as_str()`.
pub fn queue_starting(position: Option<i64>, progress: Option<&str>) -> bool {
    position == Some(0) && matches!(progress, None | Some("failed" | "cancelled" | "paused"))
}

/// The progress block of a queue_starting game: an indeterminate bar saying "Starting…" (in the language shown).
///
/// PORT-NOTE: the constant QUEUE_STARTING_VIEW, whose message was a getter.
pub fn queue_starting_view() -> ProgressView {
    ProgressView {
        state: InstallState::Starting,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: Some(t("state.queue.starting")),
        stalled: None,
    }
}

/// What [`queue_summary`] says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSummary {
    pub text: Option<String>,
    pub label: String,
    pub paused: bool,
}

/// The system bar's downloads item, from the queue and the active download's percent (`None`: unknown): its text (the
/// percent), its label, and whether it reads as paused (the active download is, or with none active every game is):
/// no percent then.
pub fn queue_summary(entries: &[InstallQueueEntry], percent: Option<f64>) -> QueueSummary {
    let active = active_queue_entry(entries);
    let paused = active.map_or_else(|| queue_all_paused(entries), is_paused);
    let text = percent
        .filter(|_| !paused)
        .map(|percent| format!("{}%", js_round(percent)));
    let waiting = entries.len() - usize::from(active.is_some());
    let mut label = match (active, paused, &text) {
        (Some(active), true, _) => tv(
            "state.queue.summary.activePaused",
            translate_vars! { "title" => &active.title },
        ),
        (Some(active), false, Some(text)) => tv(
            "state.queue.summary.downloadingPercent",
            translate_vars! { "title" => &active.title, "percent" => text },
        ),
        (Some(active), false, None) => tv(
            "state.queue.summary.downloading",
            translate_vars! { "title" => &active.title },
        ),
        (None, true, _) => t("state.queue.summary.allPaused"),
        (None, false, _) => t("state.queue.summary.downloads"),
    };
    if waiting > 0 {
        let more = tv(
            "state.queue.summary.waiting",
            translate_vars! { "count" => waiting },
        );
        if !label.is_empty() && !more.is_empty() {
            label.push_str(", ");
        }
        label.push_str(&more);
    }
    QueueSummary {
        text,
        label,
        paused,
    }
}

/// The game downloading now, if any.
pub fn active_queue_entry(entries: &[InstallQueueEntry]) -> Option<&InstallQueueEntry> {
    entries
        .iter()
        .find(|e| e.state == InstallQueueEntryState::Active)
}

/// After Move up / Move down on a waiting row: the part of that row to focus ("up", "down" or "remove"), given the
/// queue as it is now. The `pressed` arrow ("up" or "down") while it is still enabled; once it turned disabled (the
/// row reached the top or the bottom) the other arrow, else Remove. `None` when the game is no longer waiting (it
/// started or left the queue).
pub fn queue_move_focus_part(
    entries: &[InstallQueueEntry],
    game_id: &str,
    pressed: &'static str,
) -> Option<&'static str> {
    let waiting: Vec<&InstallQueueEntry> = entries
        .iter()
        .filter(|e| e.state == InstallQueueEntryState::Waiting)
        .collect();
    let index = waiting.iter().position(|e| e.game_id == game_id)?;
    let enabled = |part: &str| match part {
        "up" => index > 0,
        _ => index + 1 < waiting.len(),
    };
    let other = if pressed == "up" { "down" } else { "up" };
    if enabled(pressed) {
        return Some(pressed);
    }
    Some(if enabled(other) { other } else { "remove" })
}

/// 1 -> 'Next in line', 2 -> '2nd in line', 3 -> '3rd in line'. The ordinal's form follows the language's own rules
/// (CLDR's ordinal plurals: English 'one' is 1st, 21st, 'two' 2nd, 'few' 3rd, 'other' 4th, 11th...).
pub fn queue_place_text(position: i64) -> String {
    if position <= 1 {
        return t("state.queue.place.next");
    }
    let key = match ordinal_form(position) {
        PluralCategory::One => "state.queue.place.one",
        PluralCategory::Two => "state.queue.place.two",
        PluralCategory::Few => "state.queue.place.few",
        _ => "state.queue.place.other",
    };
    tv(key, translate_vars! { "position" => position })
}

/// `new Intl.PluralRules(currentLanguage(), { type: 'ordinal' }).select(n)`.
fn ordinal_form(n: i64) -> PluralCategory {
    let options = PluralRulesOptions::default().with_type(PluralRuleType::Ordinal);
    current_language()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| PluralRules::try_new((&locale).into(), options).ok())
        .map_or(PluralCategory::Other, |rules| rules.category_for(n))
}

/// The toast for a game that went into the queue rather than starting: names the download it waits for (the
/// 'installs:queue' event that put it there arrives before the call's answer).
pub fn queued_toast_text(title: &str, game_id: &str) -> String {
    let state = INSTALL_QUEUE_STORE.get_state();
    match active_queue_entry(&state.entries).filter(|active| active.game_id != game_id) {
        Some(active) => tv(
            "state.queue.queuedAfter",
            translate_vars! { "title" => title, "active" => &active.title },
        ),
        None => tv("state.queue.queued", translate_vars! { "title" => title }),
    }
}

/// True while another game than this one downloads: a new download of this one would wait in the queue.
pub fn queue_busy_with_other(game_id: &str) -> bool {
    INSTALL_QUEUE_STORE
        .with(|s| active_queue_entry(&s.entries).is_some_and(|active| active.game_id != game_id))
}
