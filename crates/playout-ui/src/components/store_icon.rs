//! A store's badge before its name in Filters > Platform: the port of StoreIcon.tsx.

use dioxus::prelude::*;
use playout_shared::platforms::{PC_PLATFORM, STORE_PLATFORMS};
use playout_shared::types::StoreSourceId;

use crate::components::platform_badge::PlatformBadge;

/// A store's badge before its name in Filters > Platform below the line (the same round badge game cards show for the
/// store), or the PC badge for Other and any id that is not a store, in the box Platform's console pictures use so the
/// rows line up.
#[component]
pub fn StoreIcon(#[props(into)] store_id: String) -> Element {
    let platform = store_id
        .parse::<StoreSourceId>()
        .ok()
        .and_then(|store| STORE_PLATFORMS.get(&store))
        .unwrap_or(&PC_PLATFORM);
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            PlatformBadge { platform: platform.clone(), size: "calc(32 * var(--u))" }
        }
    }
}
