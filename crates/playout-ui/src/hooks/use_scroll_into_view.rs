//! Keeps the focused element in view: the port of hooks/useScrollIntoView.ts.

use crate::dom::{self, NodeRef, ScrollBehavior, ScrollLogicalPosition};
use crate::react::*;
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{InputMethod, UI_STORE};

/// The options of [`use_scroll_into_view`] (not the browser's of the same name: that is
/// `dom::ScrollIntoViewOptions`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollIntoViewOptions {
    /// Default `Center` (cards centre themselves in their row).
    pub inline: Option<ScrollLogicalPosition>,
    /// Default `Nearest`.
    pub block: Option<ScrollLogicalPosition>,
    /// Also scroll when the focus came from mouse hover or touch (default false: a hovered card must not slide away
    /// under the cursor).
    pub pointer: Option<bool>,
}

/// Scroll the element into view whenever `active` becomes true (typically the element's `focused` state):
/// centred along the row, nearest across it, smoothly unless settings.ui.animations is off.
pub fn use_scroll_into_view(node: NodeRef, active: bool, options: Option<ScrollIntoViewOptions>) {
    let options = options.unwrap_or_default();
    let inline = options.inline.unwrap_or(ScrollLogicalPosition::Center);
    let block = options.block.unwrap_or(ScrollLogicalPosition::Nearest);
    let pointer = options.pointer.unwrap_or(false);
    use_effect_with(
        (node, active, inline, block, pointer),
        |&(node, active, inline, block, pointer)| {
            if active {
                scroll_into_view_now(node, inline, block, pointer);
            }
        },
    );
}

/// What [`use_scroll_into_view`] does when its element becomes active.
pub fn scroll_into_view_now(
    node: NodeRef,
    inline: ScrollLogicalPosition,
    block: ScrollLogicalPosition,
    pointer: bool,
) {
    let method = UI_STORE.with(|s| s.input_method);
    if !pointer && matches!(method, InputMethod::Mouse | InputMethod::Touch) {
        return;
    }
    let animations = SETTINGS_STORE.with(|s| s.settings.as_ref().map_or(true, |s| s.ui.animations));
    node.scroll_into_view(dom::ScrollIntoViewOptions {
        inline,
        block,
        behavior: if animations {
            ScrollBehavior::Smooth
        } else {
            ScrollBehavior::Auto
        },
    });
}
