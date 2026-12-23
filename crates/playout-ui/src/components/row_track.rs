use dioxus::prelude::*;

use crate::dom::NodeRef;

/// The scroll track (.row__track) of the enclosing Row, for children that need to observe it (WindowedCards
/// reads scrollLeft/clientWidth). `None`: the default outside any Row.
///
/// A Row provides it once and never changes it, so the context is the value itself, not a signal.
#[derive(Clone, Copy, PartialEq)]
pub struct RowTrackContext(pub Option<NodeRef>);

pub fn use_row_track() -> Option<NodeRef> {
    try_use_context::<RowTrackContext>().and_then(|context| context.0)
}
