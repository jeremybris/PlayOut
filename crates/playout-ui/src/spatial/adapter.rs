//! The layout adapter: everything the engine needs from the page (`adapter/types.ts`, `adapter/web.ts`,
//! `adapter/getboundingclientrect.ts` and `measureLayout.ts` of the core).
//!
//! The engine itself never touches the DOM: it measures, marks the focused node and listens for keys through a
//! [`LayoutAdapter`]. [`BaseWebAdapter`] is the one the renderer runs with; a test (or a different host) passes its
//! own in [`InitExtras::layout_adapter`](super::InitExtras).

use std::cell::RefCell;
use std::rc::Rc;

use futures::future::LocalBoxFuture;
use serde::Deserialize;
use serde_json::json;

use crate::dom::{self, DomEvent, EventReply, ListenOptions, NodeRef};
use crate::react::Unsubscribe;
use crate::rt;

use super::types::FocusableComponentLayout;

/// `FocusOptions` of `node.focus(options)` (`domNodeFocusOptions`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomNodeFocusOptions {
    pub prevent_scroll: bool,
}

/// `service.options`: the settings of the engine an adapter acts on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdapterOptions {
    pub should_focus_dom_node: bool,
    pub dom_node_focus_options: DomNodeFocusOptions,
    pub should_use_native_events: bool,
}

/// One focusable to measure.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasureTarget {
    pub focus_key: String,
    pub node: Option<NodeRef>,
}

/// The answer of [`LayoutAdapter::measure_layouts`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeasuredLayouts {
    /// One layout per target, in order (a missing one counts as an empty layout).
    pub layouts: Vec<FocusableComponentLayout>,
    /// `window.innerWidth` (the origin of a right-to-left layout), when the adapter knows it.
    pub window_inner_width: Option<f64>,
}

/// What a key event can be matched against a key map with: Norigin's `getKeyCode(event)` was
/// `event.keyCode || event.code || event.key`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyCodes {
    /// The legacy `keyCode` (see [`legacy_key_code`]).
    pub key_code: Option<u32>,
    pub code: String,
    pub key: String,
}

impl KeyCodes {
    pub fn of(event: &DomEvent) -> Self {
        Self {
            key_code: legacy_key_code(&event.key, &event.code),
            code: event.code.clone(),
            key: event.key.clone(),
        }
    }

    /// `codeList.includes(keyCode)`.
    ///
    /// PORT-NOTE: the page's events arrive without `keyCode` (`dom::DomEvent` carries `key` and `code`), so a
    /// numeric entry is compared with the legacy code derived from them, and a text entry with `code` and `key`.
    /// Norigin compared a text entry only when the browser reported no `keyCode`; here it always counts, so a key
    /// map written with `KeyboardEvent.code` names works.
    pub fn matches(&self, entry: &str) -> bool {
        if entry.is_empty() {
            return false;
        }
        if let Ok(number) = entry.parse::<u32>() {
            if self.key_code == Some(number) {
                return true;
            }
        }
        entry == self.code || entry == self.key
    }
}

/// The legacy `KeyboardEvent.keyCode` of a key, for the keys whose code does not depend on the keyboard layout:
/// navigation and editing keys, digits, letters, the numeric pad and the function keys.
pub fn legacy_key_code(key: &str, code: &str) -> Option<u32> {
    let by_key = match key {
        "Backspace" => Some(8),
        "Tab" => Some(9),
        "Enter" => Some(13),
        "Shift" => Some(16),
        "Control" => Some(17),
        "Alt" => Some(18),
        "Pause" => Some(19),
        "CapsLock" => Some(20),
        "Escape" => Some(27),
        " " => Some(32),
        "PageUp" => Some(33),
        "PageDown" => Some(34),
        "End" => Some(35),
        "Home" => Some(36),
        "ArrowLeft" => Some(37),
        "ArrowUp" => Some(38),
        "ArrowRight" => Some(39),
        "ArrowDown" => Some(40),
        "Insert" => Some(45),
        "Delete" => Some(46),
        _ => None,
    };
    if by_key.is_some() {
        return by_key;
    }
    let numbered = |prefix: &str, base: u32, max: u32| -> Option<u32> {
        let number: u32 = code.strip_prefix(prefix)?.parse().ok()?;
        (number <= max).then_some(base + number)
    };
    if let Some(letter) = code.strip_prefix("Key") {
        let mut chars = letter.chars();
        if let (Some(letter), None) = (chars.next(), chars.next()) {
            if letter.is_ascii_uppercase() {
                return Some(letter as u32);
            }
        }
    }
    numbered("Digit", 48, 9)
        .or_else(|| numbered("Numpad", 96, 9))
        .or_else(|| {
            let number: u32 = code.strip_prefix('F')?.parse().ok()?;
            (1..=24).contains(&number).then_some(111 + number)
        })
        .or(match code {
            "Space" => Some(32),
            "NumpadEnter" => Some(13),
            _ => None,
        })
}

/// What an adapter calls when a key of the key map goes down or up (`AddEventListenersOptions`).
#[derive(Clone)]
pub struct KeyEventListeners {
    /// The key name (`"left"`, `"enter"`, ...) the engine's key map gives these codes, if any.
    pub key_for: Rc<dyn Fn(&KeyCodes) -> Option<String>>,
    pub key_down: Rc<dyn Fn(&str)>,
    pub key_up: Rc<dyn Fn(&str)>,
}

/// `LayoutAdapter`: how the engine reaches the page.
pub trait LayoutAdapter {
    /// Start listening for key events and report those the key map knows.
    fn add_event_listeners(&self, listeners: KeyEventListeners, options: AdapterOptions);
    fn remove_event_listeners(&self);
    /// `measureLayout(component)`, for several components in one go.
    fn measure_layouts(&self, targets: Vec<MeasureTarget>) -> LocalBoxFuture<'static, MeasuredLayouts>;
    /// Where the components stand in the document: one place per node, in order, counted from the first element that
    /// ends (an element comes after the ones it holds, siblings come in document order). `None` for a node that is
    /// not in the page; an empty answer when the adapter cannot tell, and the engine keeps the order it has.
    ///
    /// PORT-NOTE: an addition, see [`SpatialNavigationService::next_order`](super::SpatialNavigationService).
    fn document_order(&self, _nodes: Vec<Option<NodeRef>>) -> LocalBoxFuture<'static, Vec<Option<u64>>> {
        Box::pin(std::future::ready(Vec::new()))
    }
    /// The component lost the focus.
    fn blur_node(&self, node: Option<NodeRef>, options: AdapterOptions);
    /// The component got the focus.
    fn focus_node(&self, node: Option<NodeRef>, options: AdapterOptions);
}

// DOM-JS: transliteration of measureLayout() / getRect() (core, measureLayout.ts) and of
// GetBoundingClientRectAdapter.measureLayout (adapter/getboundingclientrect.ts), for a list of elements. The walk up
// the offsetParent chain reads layout in a loop and has to see one state of the page for every element.
const MEASURE_LAYOUTS_JS: &str = r#"
const ELEMENT_NODE = 1;
const getRect = (node) => {
  let offsetParent = node.offsetParent;
  const height = node.offsetHeight;
  const width = node.offsetWidth;
  let left = node.offsetLeft;
  let top = node.offsetTop;
  while (offsetParent && offsetParent.nodeType === ELEMENT_NODE) {
    left += offsetParent.offsetLeft - offsetParent.scrollLeft;
    top += offsetParent.offsetTop - offsetParent.scrollTop;
    offsetParent = offsetParent.offsetParent;
  }
  return { height, left, top, width };
};
const EMPTY = [0, 0, 0, 0, 0, 0];
const layouts = args.nodes.map((target) => {
  const node = target ? po.node(target) : null;
  if (args.rect) {
    if (node && node.getBoundingClientRect) {
      const rect = node.getBoundingClientRect();
      return [rect.x, rect.y, rect.width, rect.height, rect.left, rect.top];
    }
    return EMPTY;
  }
  const relativeNode = node && node.parentElement;
  if (node && relativeNode) {
    const relativeRect = getRect(relativeNode);
    const { height, left, top, width } = getRect(node);
    return [left - relativeRect.left, top - relativeRect.top, width, height, left, top];
  }
  return EMPTY;
});
return { w: window.innerWidth, l: layouts };
"#;

// DOM-JS: the document order of a list of elements (no counterpart in the original, where the order of React's effects
// gave it). One pass over the page; the elements are named by their `data-ref`, of which the first one counts, as in
// po.node().
const DOCUMENT_ORDER_JS: &str = r#"
const places = new Map();
const open = [];
let place = 0;
const end = (element) => {
  const ref = element.getAttribute('data-ref');
  if (!places.has(ref)) places.set(ref, place++);
};
for (const element of document.querySelectorAll('[data-ref]')) {
  while (open.length && !open[open.length - 1].contains(element)) end(open.pop());
  open.push(element);
}
while (open.length) end(open.pop());
return args.refs.map((ref) => (places.has(ref) ? places.get(ref) : null));
"#;

/// The answer of [`MEASURE_LAYOUTS_JS`]: `[x, y, width, height, left, top]` per element. A number the page could
/// not give (`offsetLeft` of an SVG element is `undefined`) arrives as `null` and is NaN, as it was in the original.
#[derive(Deserialize)]
struct MeasureAnswer {
    #[serde(default)]
    w: Option<f64>,
    #[serde(default)]
    l: Vec<[Option<f64>; 6]>,
}

/// `BaseWebAdapter`: the page as the renderer's WebView shows it.
///
/// - Layouts are measured with `offsetLeft` / `offsetTop` / `offsetWidth` / `offsetHeight` summed up the
///   `offsetParent` chain (scroll offsets subtracted): page coordinates that CSS transforms do not move. With
///   `use_get_bounding_client_rect` they are `getBoundingClientRect()` instead (Norigin's deprecated option, the
///   `GetBoundingClientRectAdapter`).
/// - The focused element gets `data-focused="true"`, and the DOM focus when `should_focus_dom_node` is on.
/// - Keys are the window's `keydown` / `keyup`.
#[derive(Default)]
pub struct BaseWebAdapter {
    use_get_bounding_client_rect: bool,
    listeners: RefCell<Vec<Unsubscribe>>,
}

impl BaseWebAdapter {
    pub fn new() -> Self {
        Self::default()
    }
}

/// `GetBoundingClientRectAdapter`: [`BaseWebAdapter`] measuring with `getBoundingClientRect()`.
pub struct GetBoundingClientRectAdapter(BaseWebAdapter);

impl GetBoundingClientRectAdapter {
    pub fn new() -> Self {
        Self(BaseWebAdapter {
            use_get_bounding_client_rect: true,
            listeners: RefCell::new(Vec::new()),
        })
    }
}

impl Default for GetBoundingClientRectAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutAdapter for BaseWebAdapter {
    fn add_event_listeners(&self, listeners: KeyEventListeners, options: AdapterOptions) {
        self.remove_event_listeners();
        if !rt::has_runtime() {
            // No window (a plain unit test): there is no page to listen to.
            return;
        }
        let key_up = {
            let listeners = listeners.clone();
            dom::listen(NodeRef::window(), "keyup", ListenOptions::DEFAULT, move |event| {
                if let Some(key) = (listeners.key_for)(&KeyCodes::of(event)) {
                    (listeners.key_up)(&key);
                }
            })
        };
        let key_down = if options.should_use_native_events {
            dom::listen(NodeRef::window(), "keydown", ListenOptions::DEFAULT, move |event| {
                if let Some(key) = (listeners.key_for)(&KeyCodes::of(event)) {
                    (listeners.key_down)(&key);
                }
            })
        } else {
            // The engine keeps the keys of its key map to itself: the page has to wait for the answer.
            dom::listen_sync(NodeRef::window(), "keydown", ListenOptions::DEFAULT, move |event| {
                let Some(key) = (listeners.key_for)(&KeyCodes::of(event)) else {
                    return EventReply::NONE;
                };
                (listeners.key_down)(&key);
                EventReply::PREVENT_AND_STOP
            })
        };
        *self.listeners.borrow_mut() = vec![key_up, key_down];
    }

    fn remove_event_listeners(&self) {
        let listeners = std::mem::take(&mut *self.listeners.borrow_mut());
        for stop in listeners {
            stop();
        }
    }

    fn measure_layouts(&self, targets: Vec<MeasureTarget>) -> LocalBoxFuture<'static, MeasuredLayouts> {
        let rect = self.use_get_bounding_client_rect;
        Box::pin(async move {
            let nodes: Vec<Option<NodeRef>> = targets.iter().map(|target| target.node).collect();
            let answer: Option<MeasureAnswer> = if nodes.iter().any(Option::is_some) {
                dom::js(MEASURE_LAYOUTS_JS, json!({ "nodes": nodes, "rect": rect })).await
            } else {
                None
            };
            let (window_inner_width, measured) = match answer {
                Some(answer) => (answer.w, answer.l),
                None => (None, Vec::new()),
            };
            let number = |value: Option<f64>| value.unwrap_or(f64::NAN);
            let layouts = targets
                .iter()
                .enumerate()
                .map(|(index, target)| match measured.get(index) {
                    Some([x, y, width, height, left, top]) => FocusableComponentLayout {
                        x: number(*x),
                        y: number(*y),
                        width: number(*width),
                        height: number(*height),
                        left: number(*left),
                        top: number(*top),
                        node: target.node,
                    },
                    // No page (a headless test): what measuring a detached node gave.
                    None => FocusableComponentLayout {
                        node: target.node,
                        ..FocusableComponentLayout::default()
                    },
                })
                .collect();
            MeasuredLayouts {
                layouts,
                window_inner_width,
            }
        })
    }

    fn document_order(&self, nodes: Vec<Option<NodeRef>>) -> LocalBoxFuture<'static, Vec<Option<u64>>> {
        Box::pin(async move {
            let refs: Vec<String> = nodes
                .iter()
                .map(|node| node.map(|node| node.attr_value()).unwrap_or_default())
                .collect();
            let places: Option<Vec<Option<u64>>> =
                dom::js(DOCUMENT_ORDER_JS, json!({ "refs": refs })).await;
            places.unwrap_or_default()
        })
    }

    fn blur_node(&self, node: Option<NodeRef>, _options: AdapterOptions) {
        // PORT-NOTE: the original left the attribute when `shouldFocusDOMNode` was off and relied on the element's next
        // render to take it off. A control that gets the focus and loses it before it renders (a click on a Settings
        // entry, a card behind a window that opens) has nothing to change in that render, and kept looking focused.
        if let Some(node) = node {
            node.remove_attr("data-focused");
        }
    }

    fn focus_node(&self, node: Option<NodeRef>, options: AdapterOptions) {
        let Some(node) = node else { return };
        if options.should_focus_dom_node {
            if options.dom_node_focus_options.prevent_scroll {
                node.focus_prevent_scroll();
            } else {
                node.focus();
            }
        }
        // As in the original, the attribute is set whatever `should_focus_dom_node` says (`blur_node` takes it off).
        node.set_attr("data-focused", "true");
    }
}

impl LayoutAdapter for GetBoundingClientRectAdapter {
    fn add_event_listeners(&self, listeners: KeyEventListeners, options: AdapterOptions) {
        self.0.add_event_listeners(listeners, options)
    }

    fn remove_event_listeners(&self) {
        self.0.remove_event_listeners()
    }

    fn measure_layouts(&self, targets: Vec<MeasureTarget>) -> LocalBoxFuture<'static, MeasuredLayouts> {
        self.0.measure_layouts(targets)
    }

    fn document_order(&self, nodes: Vec<Option<NodeRef>>) -> LocalBoxFuture<'static, Vec<Option<u64>>> {
        self.0.document_order(nodes)
    }

    fn blur_node(&self, node: Option<NodeRef>, options: AdapterOptions) {
        self.0.blur_node(node, options)
    }

    fn focus_node(&self, node: Option<NodeRef>, options: AdapterOptions) {
        self.0.focus_node(node, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_key_codes_of_the_default_key_map() {
        assert_eq!(legacy_key_code("ArrowLeft", "ArrowLeft"), Some(37));
        assert_eq!(legacy_key_code("ArrowUp", "ArrowUp"), Some(38));
        assert_eq!(legacy_key_code("ArrowRight", "ArrowRight"), Some(39));
        assert_eq!(legacy_key_code("ArrowDown", "ArrowDown"), Some(40));
        assert_eq!(legacy_key_code("Enter", "Enter"), Some(13));
        assert_eq!(legacy_key_code("Enter", "NumpadEnter"), Some(13));
        assert_eq!(legacy_key_code("a", "KeyA"), Some(65));
        assert_eq!(legacy_key_code("7", "Digit7"), Some(55));
        assert_eq!(legacy_key_code("7", "Numpad7"), Some(103));
        assert_eq!(legacy_key_code("F5", "F5"), Some(116));
        assert_eq!(legacy_key_code(" ", "Space"), Some(32));
        assert_eq!(legacy_key_code("é", "Digit2"), Some(50));
        assert_eq!(legacy_key_code("ù", "Quote"), None);
    }

    #[test]
    fn a_key_map_entry_is_a_legacy_code_a_code_or_a_key() {
        let codes = KeyCodes {
            key_code: Some(37),
            code: "ArrowLeft".into(),
            key: "ArrowLeft".into(),
        };
        assert!(codes.matches("37"));
        assert!(codes.matches("ArrowLeft"));
        assert!(!codes.matches("39"));
        assert!(!codes.matches("PlayOut:unbound"));
        assert!(!codes.matches(""));
        let letter = KeyCodes {
            key_code: Some(65),
            code: "KeyA".into(),
            key: "a".into(),
        };
        assert!(letter.matches("KeyA") && letter.matches("a") && letter.matches("65"));
    }

    #[test]
    fn a_missing_number_is_nan() {
        let answer: MeasureAnswer =
            serde_json::from_value(json!({ "w": 1920, "l": [[1, 2, 3, 4, null, 6]] })).unwrap();
        assert_eq!(answer.w, Some(1920.0));
        assert_eq!(answer.l[0][0], Some(1.0));
        assert_eq!(answer.l[0][4], None);
    }
}
