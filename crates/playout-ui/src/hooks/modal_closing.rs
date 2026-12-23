//! Exit-animation hand-off between the App's ModalHost and the Modal component: the port of hooks/modalClosing.ts.

use std::sync::LazyLock;

use dioxus::prelude::*;
use regex::Regex;

use crate::dom::NodeRef;

/// Exit-animation hand-off between App's ModalHost and the Modal component. A modal that left the ui
/// store's stack stays mounted (ModalHost keeps it) until its exit animation ends; the host tells the
/// Modal that it is closing through this context and the Modal reports back when the animation is done.
#[derive(Clone, Debug, PartialEq)]
pub struct ModalClosing {
    pub closing: bool,
    /// Called by the Modal when its exit animation has ended (or at once when there is none).
    pub on_closed: EventHandler<()>,
}

/// The React context: provided as a `Signal<ModalClosingContext>`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModalClosingContext(pub ModalClosing);

/// The hand-off of the modal the calling component is in; "not closing", with an `on_closed` that does nothing,
/// outside a ModalHost.
pub fn use_modal_closing() -> ModalClosing {
    let ignore = use_callback(|_: ()| {});
    try_use_context::<Signal<ModalClosingContext>>()
        .map(|context| context.read().0.clone())
        .unwrap_or(ModalClosing {
            closing: false,
            on_closed: ignore,
        })
}

/// Upper bound for an exit animation (ms) whose real duration is not known: the Library screen's exit, and
/// a modal whose --dur-modal cannot be read.
pub const MODAL_EXIT_FALLBACK_MS: u64 = 400;

/// Slack on top of --dur-modal before the host gives up on a modal's animationend (ms): a few frames.
pub const MODAL_EXIT_SLACK_MS: u64 = 70;

/// A computed CSS time: "180ms", "0.18s", ".18s".
static DURATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]*\.?[0-9]+)(ms|s)$").expect("a valid pattern"));

/// How long ModalHost waits for a closing modal's animationend before it removes the modal (input is
/// frozen meanwhile): just over the real exit duration, so a lost animationend costs a few frames rather
/// than MODAL_EXIT_FALLBACK_MS. `dur_modal` is the computed --dur-modal ("180ms", "0.18s", "0ms"); 0
/// (animations off, reduced motion) means there is no exit animation to wait for. A value that cannot be
/// read keeps the upper bound.
pub fn modal_exit_fallback_ms(dur_modal: Option<&str>) -> u64 {
    let Some(found) = DURATION_RE.captures(dur_modal.unwrap_or("").trim()) else {
        return MODAL_EXIT_FALLBACK_MS;
    };
    let unit = if &found[2] == "s" { 1000.0 } else { 1.0 };
    let duration = found[1].parse::<f64>().unwrap_or(f64::NAN) * unit;
    if !duration.is_finite() {
        return MODAL_EXIT_FALLBACK_MS;
    }
    if duration <= 0.0 {
        return 0;
    }
    // `as` saturates, so a huge duration is capped by the bound like any other.
    MODAL_EXIT_FALLBACK_MS.min((duration.ceil() as u64).saturating_add(MODAL_EXIT_SLACK_MS))
}

/// modal_exit_fallback_ms for the document's current --dur-modal (tokens.css zeroes it with animations off).
pub async fn current_modal_exit_fallback_ms() -> u64 {
    let value = NodeRef::html().computed_style("--dur-modal").await;
    modal_exit_fallback_ms(value.as_deref())
}
