//! Whether a CSS media query matches: the port of hooks/useMediaQuery.ts.

use dioxus::prelude::*;

use crate::react::*;
use crate::{dom, rt};

/// Whether a CSS media query matches now; re-renders when that changes (window resize, display change).
///
/// PORT-NOTE: `matchMedia` lives in the page and answers asynchronously, so the first render gets `false` (what the
/// original answered without a page) and the real value follows as soon as the page has replied.
pub fn use_media_query(query: &str) -> bool {
    let mut matches = use_signal(|| false);
    use_effect_with(query.to_string(), move |query| {
        let off = dom::watch_media(query, move |now| {
            set_if_changed(&mut matches, now);
        });
        let query = query.clone();
        let first = rt::spawn_detached(async move {
            let now = dom::match_media(&query).await;
            set_if_changed(&mut matches, now);
        });
        move || {
            first.cancel();
            off();
        }
    });
    matches()
}
