//! Settings › Convert's run as the core reports it, and the toasts of the conversions: those started from a game's Play
//! menu and Trim Games' own. The port of state/convert.ts.
//!
//! Importing the module subscribed to 'convert:progress', 'trim:started' and 'trim:skipped': [`init`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use playout_shared::api::ApiResult;
use playout_shared::convert::{ConvertItem, ConvertItemState, ConvertRequest, ConvertStatus};
use playout_shared::translate_vars;
use playout_shared::types::{
    PlayOutEvent, PlayOutEventName, TrimSkippedPayload, TrimStartedPayload,
};

use super::ui::{show_event_toast, EventToast, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::hooks::use_park_hold::set_park_hold_for;
use crate::i18n::tv;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

/// Settings › Convert's run as the core reports it ('convert:progress'): the converter's download and each file's
/// state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConvertState {
    pub status: Option<ConvertStatus>,
}

pub static CONVERT_STORE: StoreApi<ConvertState> = create(ConvertState::default);

/// `useConvertStore(selector)`.
pub fn use_convert_store<S: PartialEq + 'static>(
    selector: impl Fn(&ConvertState) -> S + 'static,
) -> S {
    CONVERT_STORE.use_select(selector)
}

/// A conversion whose outcome is toasted.
#[derive(Debug, Clone)]
struct Watched {
    title: String,
    to: String,
}

/// Conversions started from a game's Play menu, by path: their outcome is toasted when the run ends.
static WATCHED: WindowLocal<RefCell<HashMap<String, Watched>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));

/// Start the conversion of `path` from a game's Play menu and toast its outcome when its run ends. Its outcome is
/// toasted from this page, so the page is kept until the run ends (the core's window park). The hold is set before the
/// start is asked for: the core may report the run's end ('convert:progress', not running) before it answers, and a
/// hold set after that release would stay.
pub async fn start_watched_conversion(
    request: ConvertRequest,
    path: &str,
    title: &str,
    to: &str,
) -> ApiResult<ConvertStatus> {
    set_park_hold_for("conversion", true);
    let next = match api().start_convert(request).await {
        Ok(next) => next,
        Err(err) => {
            // Nothing started; a run already going (one watched before) keeps the hold until it ends.
            if !CONVERT_STORE.with(|s| s.status.as_ref().is_some_and(|status| status.running)) {
                set_park_hold_for("conversion", false);
            }
            return Err(err);
        }
    };
    CONVERT_STORE.set_state(|s| s.status = Some(next.clone()));
    let key = path.to_lowercase();
    if next.running {
        WATCHED.with_mut(|watched| {
            watched.insert(
                key,
                Watched {
                    title: title.to_string(),
                    to: to.to_string(),
                },
            )
        });
        return Ok(next);
    }
    // Ended already (stopped while its paths were checked): its outcome now, and nothing is held.
    set_park_hold_for("conversion", false);
    let item = next
        .items
        .iter()
        .find(|item| item.path.to_lowercase() == key);
    toast_outcome(item.and_then(|item| conversion_outcome(item, title, to)));
    Ok(next)
}

/// Toast an outcome; an error stays longer.
fn toast_outcome(outcome: Option<ConversionOutcome>) {
    if let Some(outcome) = outcome {
        let duration_ms = (outcome.kind == ToastKind::Error).then_some(8000);
        UI_STORE.toast(&outcome.text, Some(outcome.kind), duration_ms);
    }
}

/// How a watched conversion ended: its toast's text and kind (success, error or info).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionOutcome {
    pub text: String,
    pub kind: ToastKind,
}

/// The toast for one watched item that ended: its text and kind, or `None` while it has not ended.
pub fn conversion_outcome(item: &ConvertItem, title: &str, to: &str) -> Option<ConversionOutcome> {
    let detail = item.detail.as_ref().filter(|detail| !detail.is_empty());
    let (text, kind) = match item.state {
        ConvertItemState::Done => (
            match detail {
                Some(detail) => tv(
                    "state.convert.doneDetail",
                    translate_vars! { "title" => title, "format" => to, "detail" => detail },
                ),
                None => tv(
                    "state.convert.done",
                    translate_vars! { "title" => title, "format" => to },
                ),
            },
            ToastKind::Success,
        ),
        ConvertItemState::Failed => (
            match detail {
                Some(detail) => tv(
                    "state.convert.failedDetail",
                    translate_vars! { "title" => title, "detail" => detail },
                ),
                None => tv("state.convert.failed", translate_vars! { "title" => title }),
            },
            ToastKind::Error,
        ),
        ConvertItemState::Skipped => (
            match detail {
                Some(detail) => tv(
                    "state.convert.skippedDetail",
                    translate_vars! { "title" => title, "detail" => detail },
                ),
                None => tv(
                    "state.convert.skipped",
                    translate_vars! { "title" => title },
                ),
            },
            ToastKind::Info,
        ),
        ConvertItemState::Stopped => (
            tv(
                "state.convert.stopped",
                translate_vars! { "title" => title },
            ),
            ToastKind::Info,
        ),
        ConvertItemState::Queued | ConvertItemState::Running => return None,
    };
    Some(ConversionOutcome { text, kind })
}

/// What importing the module did: the store follows 'convert:progress', and Trim Games' runs and skips are toasted (it
/// converts ROM games in the background: the core's convert auto-trim). Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::ConvertProgress, |event| {
        let PlayOutEvent::ConvertProgress(status) = event else {
            return;
        };
        CONVERT_STORE.set_state(|s| s.status = Some(status.clone()));
        if status.running {
            return;
        }
        // The run ended: no outcome is waiting for this page any more.
        set_park_hold_for("conversion", false);
        for item in &status.items {
            let key = item.path.to_lowercase();
            let Some(watched) = WATCHED.with_mut(|watched| watched.remove(&key)) else {
                continue;
            };
            toast_outcome(conversion_outcome(item, &watched.title, &watched.to));
        }
    });
    let _ = api_ctx::on(PlayOutEventName::TrimStarted, |event| {
        let PlayOutEvent::TrimStarted(started) = event else {
            return;
        };
        show_event_toast(Some(trim_started_toast(started)));
    });
    let _ = api_ctx::on(PlayOutEventName::TrimSkipped, |event| {
        let PlayOutEvent::TrimSkipped(skipped) = event else {
            return;
        };
        show_event_toast(Some(trim_skipped_toast(skipped)));
    });
}

pub async fn refresh_convert_status() -> ApiResult<()> {
    let status = api().get_convert_status().await?;
    CONVERT_STORE.set_state(|s| s.status = Some(status));
    Ok(())
}

/// The toast when Trim Games (Settings › Library) starts converting games: new ones, or (`from_library`, default
/// false) the games already in the library, looked at when it was switched on.
pub fn trim_started_text(count: i64, titles: &[String], from_library: Option<bool>) -> String {
    if let Some(title) = titles
        .first()
        .filter(|title| count == 1 && !title.is_empty())
    {
        return tv(
            "state.convert.trimmingOne",
            translate_vars! { "title" => title },
        );
    }
    let key = if from_library.unwrap_or(false) {
        "state.convert.trimmingLibrary"
    } else {
        "state.convert.trimmingNew"
    };
    tv(key, translate_vars! { "count" => count })
}

/// The toast when Trim Games leaves a game (or, with `count`, several for one reason) as it is.
pub fn trim_skipped_text(title: &str, reason: &str, count: Option<i64>) -> String {
    match count.filter(|count| *count > 1) {
        Some(count) => tv(
            "state.convert.trimSkippedMany",
            translate_vars! { "count" => count, "reason" => reason },
        ),
        None => tv(
            "state.convert.trimSkipped",
            translate_vars! { "title" => title, "reason" => reason },
        ),
    }
}

pub fn trim_started_toast(started: &TrimStartedPayload) -> EventToast {
    EventToast {
        text: trim_started_text(started.count, &started.titles, started.from_library),
        kind: None,
        duration_ms: None,
    }
}

pub fn trim_skipped_toast(skipped: &TrimSkippedPayload) -> EventToast {
    EventToast {
        text: trim_skipped_text(&skipped.title, &skipped.reason, skipped.count),
        kind: Some(ToastKind::Error),
        duration_ms: Some(8000),
    }
}
