//! `createPortal(children, document.body)`.
//!
//! The renderer drew its modals, menus, toasts and the on-screen keyboard through portals: the elements live at the
//! end of `<body>`, outside every ancestor that clips, transforms or stacks, while the component stays where it is
//! in the React tree (it keeps its contexts, and its events bubble to its React parent).
//!
//! [`Portal`] keeps both halves. The component stays where it is in the Dioxus tree (so `FocusContext`, the row
//! track and every other context reach its children, and events bubble through the Dioxus tree to the logical
//! parent, as React's did), and the DOM subtree is moved, once it exists, into a layer at the end of the root
//! element. Until it is moved it is not displayed, so nothing flashes at the place it was written.
//!
//! ```ignore
//! // TS:  return createPortal(<div className="modal-backdrop">...</div>, document.body)
//! rsx! {
//!     Portal {
//!         div { class: "modal-backdrop", ... }
//!     }
//! }
//! ```
//!
//! In the page the children sit in `#root > #po-portals > div.po-portal`, both wrappers with `display: contents`
//! (no box of their own): CSS that styled the portaled element itself keeps working; a selector that depended on
//! it being a direct child of `<body>` would not (the renderer's stylesheets have none).

use dioxus::prelude::*;

use crate::dom::{ops, use_node_ref};
use crate::react::use_mount;

/// Render `children` in the page's portal layer instead of here (see the module documentation).
#[component]
pub fn Portal(children: Element) -> Element {
    let content = use_node_ref();
    use_mount(move || {
        content.run(ops::portal_in());
        // The anchor below is removed by Dioxus; the moved subtree is no longer inside it and goes here.
        move || content.run(ops::portal_out())
    });
    rsx! {
        span { class: "po-portal-anchor", style: "display: none;",
            div { "data-ref": "{content}", class: "po-portal", style: "display: contents;", {children} }
        }
    }
}
