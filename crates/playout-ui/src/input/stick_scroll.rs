//! The right stick scrolls what the player is looking at when no view takes its up / down (the Recompilation page and
//! the VR browser scroll their own pages, the library grid jumps from section to section): the nearest scrollable box around the focused control, else the top modal's,
//! else the page. It scrolls for as long as the stick is held, faster the further it is pushed, so text and controls
//! the D-pad cannot reach (the bottom of Settings › Controls) come into view.
//!
//! PORT-NOTE: the original walked the live DOM. Here one script reads the candidates in one task of the page
//! ([`ScrollScene`]) and the choice between them ([`stick_scroll_target_in`]) is Rust.

use serde::Deserialize;
use serde_json::json;

use crate::dom::{self, DomTarget, NodeRef};

/// Pixels a second at full deflection.
pub const STICK_SCROLL_SPEED: f64 = 1400.0;

/// An element as far as the choice of what to scroll reads it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScrollBox {
    /// The page's number for the element (see `DomTarget::node`): its identity.
    pub handle: u32,
    /// `el instanceof HTMLElement`.
    pub html: bool,
    /// The element is `document.body`.
    pub body: bool,
    /// `role="dialog"`.
    pub dialog: bool,
    /// `getComputedStyle(el).position`.
    pub position: String,
    /// `getComputedStyle(el).overflowY`.
    pub overflow_y: String,
    pub client_width: f64,
    pub client_height: f64,
    pub scroll_height: f64,
}

impl ScrollBox {
    fn has_more(&self) -> bool {
        self.scroll_height > self.client_height + 1.0
    }

    fn area(&self) -> f64 {
        self.client_width * self.client_height
    }

    /// The element itself, to scroll it later.
    fn node(&self) -> Option<NodeRef> {
        serde_json::from_value::<DomTarget>(json!({ "handle": self.handle }))
            .ok()?
            .node()
    }
}

/// What the page shows at the moment the stick is pushed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ScrollScene {
    /// The focused element and its ancestors, from the inside out (empty when nothing is focused).
    pub ancestors: Vec<ScrollBox>,
    /// The elements of the top modal (itself first), else of the page, whose content is taller than they are, in
    /// document order.
    pub boxes: Vec<ScrollBox>,
    /// `document.scrollingElement`.
    pub page: Option<ScrollBox>,
}

// DOM-JS: the reads of stickScrollTarget() in input/stickScroll.ts (every element of the page is looked at, and they
// must all be of one moment). Elements whose content fits are left out here to keep the answer small.
const READ_SCENE_JS: &str = r#"
const read = (el) => {
  const style = getComputedStyle(el);
  return {
    handle: po.handleOf(el),
    html: el instanceof HTMLElement,
    body: el === document.body,
    dialog: el.getAttribute('role') === 'dialog',
    position: style.position,
    overflowY: style.overflowY,
    clientWidth: el.clientWidth,
    clientHeight: el.clientHeight,
    scrollHeight: el.scrollHeight,
  };
};
const focused = document.querySelector('[data-focused="true"]') ?? document.activeElement;
const ancestors = [];
for (let el = focused; el; el = el.parentElement) ancestors.push(read(el));
const modals = document.querySelectorAll('[role="dialog"]');
const scope = modals[modals.length - 1] ?? document;
const boxes = [];
const offer = (el) => { if (el.scrollHeight > el.clientHeight + 1) boxes.push(read(el)); };
if (scope instanceof Element) offer(scope);
for (const el of scope.querySelectorAll('*')) offer(el);
const page = document.scrollingElement;
return { ancestors, boxes, page: page ? read(page) : null };
"#;

fn scrolls_vertically(el: &ScrollBox) -> bool {
    el.html && el.has_more() && matches!(el.overflow_y.as_str(), "auto" | "scroll" | "overlay")
}

/// The nearest scrollable element of `ancestors` (an element and its ancestors, from the inside out), or `None`.
pub fn scrollable_around(ancestors: &[ScrollBox]) -> Option<&ScrollBox> {
    ancestors.iter().find(|el| scrolls_vertically(el))
}

/// The place among `ancestors` of the floating menu the focused control is in (a drop-down, the Play menu: drawn over
/// the page, position fixed), before any dialog around it; `None` when it is in no such menu.
fn floating_menu_of(ancestors: &[ScrollBox]) -> Option<usize> {
    for (index, el) in ancestors.iter().enumerate() {
        if el.body || el.dialog {
            return None;
        }
        if el.position == "fixed" {
            return Some(index);
        }
    }
    None
}

/// What the right stick scrolls in `scene`, in the top modal (else the page): the box around the focused control when
/// it is a main one (at least half the size of the biggest), else the biggest box that scrolls (Settings: its content,
/// not the column of sections on its left).
pub fn stick_scroll_target_in(scene: &ScrollScene) -> Option<&ScrollBox> {
    // A drop-down is open: only its own list scrolls (the page behind it would leave it floating over other rows).
    if let Some(menu) = floating_menu_of(&scene.ancestors) {
        return scrollable_around(&scene.ancestors[..=menu]);
    }
    let boxes: Vec<&ScrollBox> = scene
        .boxes
        .iter()
        .filter(|el| scrolls_vertically(el))
        .collect();
    let biggest = boxes
        .iter()
        .copied()
        .reduce(|best, el| if el.area() > best.area() { el } else { best });
    if let Some(around) = scrollable_around(&scene.ancestors) {
        let in_scope = boxes.iter().any(|el| el.handle == around.handle);
        if in_scope && biggest.is_none_or(|biggest| around.area() * 2.0 >= biggest.area()) {
            return Some(around);
        }
    }
    if biggest.is_some() {
        return biggest;
    }
    scene
        .page
        .as_ref()
        .filter(|page| page.html && page.has_more())
}

/// What the right stick scrolls now (see [`stick_scroll_target_in`]).
pub async fn stick_scroll_target() -> Option<NodeRef> {
    let scene: ScrollScene = dom::js(READ_SCENE_JS, json!({})).await?;
    stick_scroll_target_in(&scene)?.node()
}

/// How far the stick's vertical `deflection` (-1 up .. 1 down, past the dead zone) scrolls in `ms` milliseconds, in
/// pixels: gently near the centre, quickly at the edge.
pub fn stick_scroll_step(deflection: f64, ms: f64) -> f64 {
    if deflection == 0.0 {
        return 0.0;
    }
    let step = ms.min(50.0) / 1000.0;
    deflection.signum() * deflection * deflection * STICK_SCROLL_SPEED * step
}

/// Scroll `target` by [`stick_scroll_step`].
pub fn stick_scroll(target: NodeRef, deflection: f64, ms: f64) {
    if deflection == 0.0 {
        return;
    }
    target.add_scroll(0.0, stick_scroll_step(deflection, ms));
}
