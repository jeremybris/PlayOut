//! Typed DOM access.
//!
//! The React renderer ran *inside* the page: `ref.current.getBoundingClientRect()`, `window.addEventListener`,
//! `requestAnimationFrame` were direct calls. This UI's Rust code runs natively and the DOM lives in the WebView, so
//! each of those is a message to the page. This module is that boundary, typed, so the ported code never writes
//! JavaScript: the page side is `dom_bridge.js`, installed once per window on first use.
//!
//! What changes compared with the browser:
//!
//! - **Writes are fire-and-forget** (`node.focus()`, `node.add_class("x")`): they are applied in the order they were
//!   issued, shortly after the current handler returns.
//! - **Reads are `async`** and answer `Option<T>`: `None` when the element is not in the page (or there is no page:
//!   unit tests). `let Some(rect) = node.rect().await else { return };`
//! - Several reads/writes that must happen **in one task** (measure, toggle a class, measure again, with no paint
//!   in between) go into one [`Batch`].
//! - **Listeners** get a serialized [`DomEvent`], not the live event. A listener that must call `preventDefault()`
//!   / `stopPropagation()` is registered with [`listen_sync`]: the page then waits for its answer.
//! - There is no `event.target` object: [`DomEvent::target`] describes it ([`DomTarget`]: tag, editable, the
//!   closest `data-ref` / `data-focus-key`) and [`DomTarget::node`] is a [`NodeRef`] to act on it later.
//!
//! Elements are addressed by a [`NodeRef`]: `let node = use_node_ref();` then `"data-ref": "{node}"` on the element
//! (the `ref={ref}` of the original). `NodeRef::window()`, `::document()`, `::html()`, `::body()`,
//! `::active_element()` and `::query(selector)` address the rest; `.query(sel)`, `.closest(sel)`, `.parent()` walk
//! from there, as `el.querySelector(sel)` / `el.closest(sel)` / `el.parentElement` did.
//!
//! Prefer Dioxus' own element event handlers (`onclick`, `onkeydown`, `onwheel`, `onpointerdown`, `onscroll`,
//! `onanimationend`, `onresize`, ...) for events on an element the component renders: they are typed, synchronous
//! (`evt.prevent_default()` works) and need no clean-up. This module is for what those cannot do: `window` and
//! `document` listeners, capture-phase listeners, elements found by selector, measurements, scrolling, focus.
//!
//! The escape hatch for a DOM algorithm no helper covers is [`js`] / [`js_run`]; UI_PORTING.md says when it is
//! allowed and how to write it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;

use base64::Engine;
use dioxus::core::use_hook;
use dioxus::document::Eval;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::react::Unsubscribe;
use crate::rt;
use crate::window_local::WindowLocal;

const BRIDGE_JS: &str = include_str!("dom_bridge.js");

/// The name of the asset handler that answers the page's synchronous calls (`/__po/sync`).
const SYNC_HANDLER: &str = "__po";

// ---------------------------------------------------------------------------------------------------------------
// The bridge of one window
// ---------------------------------------------------------------------------------------------------------------

type Handler = Rc<RefCell<dyn FnMut(Value) -> EventReply>>;

#[derive(Default)]
struct Bridge {
    installed: Cell<bool>,
    next_id: Cell<u64>,
    next_ref: Cell<u64>,
    handlers: RefCell<HashMap<u64, Handler>>,
    symbols: RefCell<Vec<Rc<str>>>,
    symbol_ids: RefCell<HashMap<Rc<str>, u32>>,
}

static BRIDGE: WindowLocal<Bridge> = WindowLocal::new(Bridge::default);

impl Bridge {
    fn next_id(&self) -> u64 {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        id
    }

    fn intern(&self, text: &str) -> u32 {
        if let Some(id) = self.symbol_ids.borrow().get(text) {
            return *id;
        }
        let text: Rc<str> = Rc::from(text);
        let mut symbols = self.symbols.borrow_mut();
        let id = symbols.len() as u32;
        symbols.push(text.clone());
        self.symbol_ids.borrow_mut().insert(text, id);
        id
    }

    fn symbol(&self, id: u32) -> Rc<str> {
        self.symbols
            .borrow()
            .get(id as usize)
            .cloned()
            .unwrap_or_else(|| Rc::from(""))
    }

    fn dispatch(&self, id: u64, data: Value) -> EventReply {
        // Taken out of the map first: the handler may add or remove listeners.
        let handler = self.handlers.borrow().get(&id).cloned();
        let Some(handler) = handler else {
            return EventReply::NONE;
        };
        // A handler that is already running (it caused this event itself, synchronously) is not re-entered.
        let Ok(mut handler) = handler.try_borrow_mut() else {
            return EventReply::NONE;
        };
        handler(data)
    }
}

/// Evaluate `script` in this window's page. `None` when there is no window (a unit test without one).
fn eval(script: String) -> Option<Eval> {
    if !rt::has_runtime() {
        return None;
    }
    Some(rt::in_root_scope(|| dioxus::document::eval(&script)))
}

/// Install the page side of this module in the current window. Idempotent, and called by every function here on
/// first use; `boot` calls it early so the first frame already has it.
pub fn install() {
    let bridge = BRIDGE.handle();
    if bridge.installed.get() || !rt::has_runtime() {
        return;
    }
    bridge.installed.set(true);
    let _ = eval(BRIDGE_JS.to_string());

    // page -> Rust, asynchronous: one channel for every listener, observer and frame loop.
    if let Some(mut channel) = eval(
        "window.__po.attach(dioxus); await new Promise(() => {}); // never ends: the channel stays open"
            .to_string(),
    ) {
        let weak = Rc::downgrade(&bridge);
        rt::spawn_detached(async move {
            while let Ok((id, data)) = channel.recv::<(u64, Value)>().await {
                let Some(bridge) = weak.upgrade() else { break };
                bridge.dispatch(id, data);
            }
        });
    }

    // page -> Rust, synchronous: answered inside the request, so the page can still preventDefault().
    let desktop = rt::in_root_scope(dioxus::core::try_consume_context::<dioxus::desktop::DesktopContext>);
    if let Some(desktop) = desktop {
        rt::in_root_scope(|| {
            desktop.register_asset_handler(SYNC_HANDLER.to_string(), |request, responder| {
                let reply = sync_request(&request).unwrap_or(EventReply::NONE);
                let body = format!(
                    r#"{{"p":{},"s":{}}}"#,
                    reply.prevent_default, reply.stop_propagation
                );
                let response = dioxus::desktop::wry::http::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json")
                    .header("Cache-Control", "no-store")
                    .body(body.into_bytes());
                match response {
                    Ok(response) => responder.respond(response),
                    Err(err) => tracing::error!("[playout:dom] sync reply: {err}"),
                }
            });
        });
    }
}

fn sync_request(request: &dioxus::desktop::AssetRequest) -> Option<EventReply> {
    let header = request.headers().get("po-data")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(header.as_bytes())
        .ok()?;
    let (id, data): (u64, Value) = serde_json::from_slice(&bytes).ok()?;
    Some(BRIDGE.with(|bridge| bridge.dispatch(id, data)))
}

fn register(handler: impl FnMut(Value) -> EventReply + 'static) -> u64 {
    install();
    let bridge = BRIDGE.handle();
    let id = bridge.next_id();
    bridge
        .handlers
        .borrow_mut()
        .insert(id, Rc::new(RefCell::new(handler)));
    id
}

/// The function that ends what `id` started in the page and forgets its handler.
fn stopper(id: u64) -> Unsubscribe {
    let weak = Rc::downgrade(&BRIDGE.handle());
    Box::new(move || {
        if let Some(bridge) = weak.upgrade() {
            bridge.handlers.borrow_mut().remove(&id);
        }
        let _ = eval(format!("window.__po.stop({id})"));
    })
}

fn to_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// NodeRef
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Base {
    Window,
    Document,
    Html,
    Body,
    Active,
    /// An element carrying `data-ref="n<id>"`.
    Ref(u64),
    /// An element the page told us about (an event's target).
    Handle(u32),
    /// `document.querySelector(selector)`.
    Query(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Step {
    None,
    Query(u32),
    Closest(u32),
    Parent,
}

const MAX_STEPS: usize = 3;

/// A way to find one element in the page: what a `RefObject<HTMLElement>` (or `window`, `document`,
/// `document.documentElement`, a `querySelector` result) was. `Copy`; resolving it happens in the page each time it
/// is used, so it is never stale and never dangling: an element that is gone simply makes writes no-ops and reads
/// `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeRef {
    base: Base,
    steps: [Step; MAX_STEPS],
}

impl NodeRef {
    const fn from_base(base: Base) -> Self {
        Self {
            base,
            steps: [Step::None; MAX_STEPS],
        }
    }

    /// A new ref for an element this code renders: put it on the element with `"data-ref": "{node}"`. In a
    /// component use [`use_node_ref`] (one ref for the life of the component).
    pub fn new() -> Self {
        let bridge = BRIDGE.handle();
        let id = bridge.next_ref.get() + 1;
        bridge.next_ref.set(id);
        Self::from_base(Base::Ref(id))
    }

    /// `window`.
    pub const fn window() -> Self {
        Self::from_base(Base::Window)
    }

    /// `document`.
    pub const fn document() -> Self {
        Self::from_base(Base::Document)
    }

    /// `document.documentElement` (`<html>`): its `dataset`, `classList`, `lang`, computed tokens.
    pub const fn html() -> Self {
        Self::from_base(Base::Html)
    }

    /// `document.body`.
    pub const fn body() -> Self {
        Self::from_base(Base::Body)
    }

    /// `document.activeElement`, looked up each time the ref is used.
    pub const fn active_element() -> Self {
        Self::from_base(Base::Active)
    }

    /// `document.querySelector(selector)`, looked up each time the ref is used. Quote attribute values with
    /// [`css_escape`]: `NodeRef::query(&format!("[data-tab-id=\"{}\"]", css_escape(&id)))`.
    pub fn query_document(selector: &str) -> Self {
        Self::from_base(Base::Query(BRIDGE.with(|b| b.intern(selector))))
    }

    /// The element whose `data-ref` attribute is `value` (the [`DomTarget::node_ref`] of an event, the `node_ref`
    /// of an [`ElementMetrics`]). `None` when `value` is not a ref this module made.
    pub fn from_attr(value: &str) -> Option<Self> {
        let id = value.strip_prefix('n')?.parse().ok()?;
        Some(Self::from_base(Base::Ref(id)))
    }

    fn step(mut self, step: Step) -> Self {
        match self.steps.iter_mut().find(|slot| **slot == Step::None) {
            Some(slot) => *slot = step,
            None => tracing::warn!(
                "[playout:dom] a NodeRef takes at most {MAX_STEPS} query/closest/parent steps; the last one was dropped"
            ),
        }
        self
    }

    /// `el.querySelector(selector)` from this element.
    pub fn query(self, selector: &str) -> Self {
        self.step(Step::Query(BRIDGE.with(|b| b.intern(selector))))
    }

    /// `el.closest(selector)`.
    pub fn closest(self, selector: &str) -> Self {
        self.step(Step::Closest(BRIDGE.with(|b| b.intern(selector))))
    }

    /// `el.parentElement`.
    pub fn parent(self) -> Self {
        self.step(Step::Parent)
    }

    /// The value of the `data-ref` attribute for this ref (`""` for refs that are not attribute-based). The same
    /// text `"{node}"` gives.
    pub fn attr_value(&self) -> String {
        self.to_string()
    }

    fn descriptor(&self) -> Value {
        let bridge = BRIDGE.handle();
        let base = match self.base {
            Base::Window => json!("w"),
            Base::Document => json!("d"),
            Base::Html => json!("h"),
            Base::Body => json!("b"),
            Base::Active => json!("a"),
            Base::Ref(id) => json!({ "r": format!("n{id}") }),
            Base::Handle(handle) => json!({ "h": handle }),
            Base::Query(symbol) => json!({ "q": &*bridge.symbol(symbol) }),
        };
        let path: Vec<Value> = self
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::None => None,
                Step::Query(symbol) => Some(json!(["q", &*bridge.symbol(*symbol)])),
                Step::Closest(symbol) => Some(json!(["c", &*bridge.symbol(*symbol)])),
                Step::Parent => Some(json!(["p", null])),
            })
            .collect();
        json!({ "b": base, "p": path })
    }
}

impl Default for NodeRef {
    fn default() -> Self {
        Self::new()
    }
}

/// The `data-ref` attribute value: `"data-ref": "{node}"`.
impl fmt::Display for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.base {
            Base::Ref(id) => write!(f, "n{id}"),
            _ => Ok(()),
        }
    }
}

/// So a `NodeRef` can be an argument of [`js`]: in the script, `window.__po.node(args.el)` is the element.
impl Serialize for NodeRef {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.descriptor().serialize(serializer)
    }
}

/// `useRef<HTMLElement>(null)`: a ref for an element of this component.
///
/// ```ignore
/// let row = use_node_ref();
/// rsx! { div { "data-ref": "{row}", class: "row" } }
/// // later:  row.scroll_into_view(ScrollIntoViewOptions::default());
/// ```
pub fn use_node_ref() -> NodeRef {
    use_hook(NodeRef::new)
}

/// `CSS.escape(value)` for a value put inside a quoted attribute selector (`[data-x="..."]`).
pub fn css_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\0' => out.push('\u{fffd}'),
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\{:x} ", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------------------------------------------

/// One DOM operation and the type of its answer. Made by the functions of [`ops`]; run with [`NodeRef::get`] /
/// [`NodeRef::run`] or queued in a [`Batch`].
pub struct Op<T> {
    name: &'static str,
    args: Value,
    answer: PhantomData<fn() -> T>,
}

impl<T> Op<T> {
    fn new(name: &'static str, args: Value) -> Self {
        Self {
            name,
            args,
            answer: PhantomData,
        }
    }
}

/// `DOMRect`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DomRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub top: f64,
    pub left: f64,
    pub right: f64,
    pub bottom: f64,
}

/// Everything layout code read off an element, in one answer (one task in the page): its rect, the
/// `client*` / `offset*` / `scroll*` numbers, the computed margins, paddings and gaps (px), its classes and
/// `dataset`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ElementMetrics {
    pub rect: DomRect,
    pub client_width: f64,
    pub client_height: f64,
    pub offset_width: f64,
    pub offset_height: f64,
    pub offset_left: f64,
    pub offset_top: f64,
    pub scroll_width: f64,
    pub scroll_height: f64,
    pub scroll_left: f64,
    pub scroll_top: f64,
    pub margin_left: f64,
    pub margin_right: f64,
    pub margin_top: f64,
    pub margin_bottom: f64,
    pub padding_left: f64,
    pub padding_right: f64,
    pub padding_top: f64,
    pub padding_bottom: f64,
    pub column_gap: f64,
    pub row_gap: f64,
    /// `el.className`.
    pub class_name: String,
    /// Lower-case tag name.
    pub tag: String,
    /// `el.dataset` (camelCase keys, as in JS: `data-card-key` is `cardKey`).
    pub data: HashMap<String, String>,
    /// The element's own `data-ref`, if it has one (see [`NodeRef::from_attr`]).
    pub node_ref: Option<String>,
    /// The element's own `data-focus-key`.
    pub focus_key: Option<String>,
}

/// `behavior` of `scrollIntoView` / `scrollTo` / `scrollBy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollBehavior {
    #[default]
    Auto,
    Smooth,
    Instant,
}

/// `ScrollLogicalPosition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollLogicalPosition {
    Start,
    Center,
    End,
    Nearest,
}

/// The argument of `el.scrollIntoView(...)`. The default is the browser's (`block: 'start'`, `inline: 'nearest'`,
/// `behavior: 'auto'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScrollIntoViewOptions {
    pub behavior: ScrollBehavior,
    pub block: ScrollLogicalPosition,
    pub inline: ScrollLogicalPosition,
}

impl Default for ScrollIntoViewOptions {
    fn default() -> Self {
        Self {
            behavior: ScrollBehavior::Auto,
            block: ScrollLogicalPosition::Start,
            inline: ScrollLogicalPosition::Nearest,
        }
    }
}

/// The constructors of every [`Op`]. `NodeRef` has a method of the same name for each (`node.rect().await`,
/// `node.add_class("x")`); use these with a [`Batch`].
pub mod ops {
    use super::*;

    // ---- reads ----
    /// Whether the element is in the page (`Some(true)`, else `None`).
    pub fn exists() -> Op<bool> {
        Op::new("exists", Value::Null)
    }
    /// `el.getBoundingClientRect()` (the viewport for `window` / `document`).
    pub fn rect() -> Op<DomRect> {
        Op::new("rect", Value::Null)
    }
    pub fn metrics() -> Op<ElementMetrics> {
        Op::new("metrics", Value::Null)
    }
    /// The metrics of `el.children`, in order.
    pub fn children_metrics() -> Op<Vec<ElementMetrics>> {
        Op::new("childrenMetrics", Value::Null)
    }
    /// The metrics of `el.querySelectorAll(selector)`, in document order.
    pub fn query_all_metrics(selector: &str) -> Op<Vec<ElementMetrics>> {
        Op::new("queryAllMetrics", json!({ "selector": selector }))
    }
    /// `el.querySelectorAll(selector).length`.
    pub fn count(selector: &str) -> Op<usize> {
        Op::new("count", json!({ "selector": selector }))
    }
    /// `getComputedStyle(el).getPropertyValue(prop)` for each of `props` (CSS names: `"column-gap"`,
    /// `"--dur-modal"`).
    pub fn computed_styles(props: &[&str]) -> Op<Vec<String>> {
        Op::new("style", json!({ "props": props }))
    }
    /// `el.isConnected`.
    pub fn is_connected() -> Op<bool> {
        Op::new("connected", Value::Null)
    }
    /// `document.activeElement === el`.
    pub fn is_active_element() -> Op<bool> {
        Op::new("isActive", Value::Null)
    }
    /// `el.contains(document.activeElement)`.
    pub fn contains_active_element() -> Op<bool> {
        Op::new("containsActive", Value::Null)
    }
    /// `el.contains(other)`.
    pub fn contains(other: NodeRef) -> Op<bool> {
        Op::new("contains", json!({ "other": other.descriptor() }))
    }
    /// `el.matches(selector)`.
    pub fn matches(selector: &str) -> Op<bool> {
        Op::new("matches", json!({ "selector": selector }))
    }
    /// `el.classList.contains(name)`.
    pub fn has_class(name: &str) -> Op<bool> {
        Op::new("hasClass", json!({ "name": name }))
    }
    /// `el.getAttribute(name)` (`None` when absent).
    pub fn attr(name: &str) -> Op<String> {
        Op::new("attr", json!({ "name": name }))
    }
    /// `el.value`.
    pub fn value() -> Op<String> {
        Op::new("value", Value::Null)
    }
    /// `el.textContent`.
    pub fn text() -> Op<String> {
        Op::new("text", Value::Null)
    }
    /// `el.hasPointerCapture(pointerId)`.
    pub fn has_pointer_capture(pointer_id: i32) -> Op<bool> {
        Op::new("hasPointerCapture", json!({ "id": pointer_id }))
    }

    /// Move the element into the page's portal layer / take it out again (`portal::Portal`).
    pub(crate) fn portal_in() -> Op<()> {
        Op::new("portalIn", Value::Null)
    }
    pub(crate) fn portal_out() -> Op<()> {
        Op::new("portalOut", Value::Null)
    }

    // ---- writes ----
    /// `el.focus({ preventScroll })`.
    pub fn focus(prevent_scroll: bool) -> Op<()> {
        Op::new("focus", json!({ "preventScroll": prevent_scroll }))
    }
    pub fn blur() -> Op<()> {
        Op::new("blur", Value::Null)
    }
    pub fn click() -> Op<()> {
        Op::new("click", Value::Null)
    }
    pub fn scroll_into_view(options: ScrollIntoViewOptions) -> Op<()> {
        Op::new(
            "scrollIntoView",
            serde_json::to_value(options).unwrap_or(Value::Null),
        )
    }
    /// `el.scrollTo({ left, top, behavior })`; a `None` axis is left alone.
    pub fn scroll_to(left: Option<f64>, top: Option<f64>, behavior: ScrollBehavior) -> Op<()> {
        let mut args = serde_json::Map::new();
        if let Some(left) = left {
            args.insert("left".into(), json!(left));
        }
        if let Some(top) = top {
            args.insert("top".into(), json!(top));
        }
        args.insert("behavior".into(), json!(behavior));
        Op::new("scrollTo", Value::Object(args))
    }
    /// `el.scrollBy({ left, top, behavior })`.
    pub fn scroll_by(left: f64, top: f64, behavior: ScrollBehavior) -> Op<()> {
        Op::new(
            "scrollBy",
            json!({ "left": left, "top": top, "behavior": behavior }),
        )
    }
    /// `el.scrollLeft = left`.
    pub fn set_scroll_left(left: f64) -> Op<()> {
        Op::new("setScroll", json!({ "left": left }))
    }
    /// `el.scrollTop = top`.
    pub fn set_scroll_top(top: f64) -> Op<()> {
        Op::new("setScroll", json!({ "top": top }))
    }
    /// `el.scrollLeft += left; el.scrollTop += top` (no read round trip).
    pub fn add_scroll(left: f64, top: f64) -> Op<()> {
        Op::new("addScroll", json!({ "left": left, "top": top }))
    }
    /// `el.classList.add(...names)`.
    pub fn add_class(names: &[&str]) -> Op<()> {
        Op::new("addClass", json!({ "names": names }))
    }
    /// `el.classList.remove(...names)`.
    pub fn remove_class(names: &[&str]) -> Op<()> {
        Op::new("removeClass", json!({ "names": names }))
    }
    /// `el.classList.toggle(name, on)`.
    pub fn toggle_class(name: &str, on: bool) -> Op<()> {
        Op::new("toggleClass", json!({ "name": name, "on": on }))
    }
    /// `el.setAttribute(name, value)`.
    pub fn set_attr(name: &str, value: &str) -> Op<()> {
        Op::new("setAttr", json!({ "name": name, "value": value }))
    }
    pub fn remove_attr(name: &str) -> Op<()> {
        Op::new("removeAttr", json!({ "name": name }))
    }
    /// `el.dataset[name] = value` (camelCase `name`, as in JS); `None` is `delete el.dataset[name]`.
    pub fn set_data(name: &str, value: Option<&str>) -> Op<()> {
        Op::new("setData", json!({ "name": name, "value": value }))
    }
    /// `el.style.setProperty(name, value)`; `None` is `el.style.removeProperty(name)`.
    pub fn set_style(name: &str, value: Option<&str>) -> Op<()> {
        Op::new("setStyle", json!({ "name": name, "value": value }))
    }
    /// `el.value = value` (an uncontrolled input; a controlled one is set through its signal).
    pub fn set_value(value: &str) -> Op<()> {
        Op::new("setValue", json!({ "value": value }))
    }
    /// `input.select()`.
    pub fn select() -> Op<()> {
        Op::new("select", Value::Null)
    }
    pub fn set_pointer_capture(pointer_id: i32) -> Op<()> {
        Op::new("setPointerCapture", json!({ "id": pointer_id }))
    }
    /// Releases the capture when the element has it (`if (el.hasPointerCapture(id)) el.releasePointerCapture(id)`).
    pub fn release_pointer_capture(pointer_id: i32) -> Op<()> {
        Op::new("releasePointerCapture", json!({ "id": pointer_id }))
    }
}

fn run_calls(calls: &[(NodeRef, &'static str, Value)]) -> Option<Eval> {
    install();
    let payload: Vec<Value> = calls
        .iter()
        .map(|(node, name, args)| json!([node.descriptor(), name, args]))
        .collect();
    eval(format!("return window.__po.run({});", to_json(&payload)))
}

fn decode<T: DeserializeOwned>(value: Value) -> Option<T> {
    if value.is_null() {
        // `()` answers come back as null: that is still "done".
        return serde_json::from_value(Value::Null).ok();
    }
    serde_json::from_value(value).ok()
}

impl NodeRef {
    /// Run a read and wait for its answer: `None` when the element is not in the page.
    pub async fn get<T: DeserializeOwned>(self, op: Op<T>) -> Option<T> {
        let eval = run_calls(&[(self, op.name, op.args)])?;
        let mut answers: Vec<Value> = eval.join().await.ok()?;
        let answer = answers.pop()?;
        if answer.is_null() {
            return None;
        }
        serde_json::from_value(answer).ok()
    }

    /// Run a write. It is applied after the current handler returns, in the order writes were issued.
    pub fn run(self, op: Op<()>) {
        let _ = run_calls(&[(self, op.name, op.args)]);
    }

    // ---- reads ----
    /// Whether the element is in the page now.
    pub async fn exists(self) -> bool {
        self.get(ops::exists()).await.unwrap_or(false)
    }
    /// `el.getBoundingClientRect()`.
    pub async fn rect(self) -> Option<DomRect> {
        self.get(ops::rect()).await
    }
    /// Rect, sizes, scroll position, margins, classes and dataset in one answer.
    pub async fn metrics(self) -> Option<ElementMetrics> {
        self.get(ops::metrics()).await
    }
    pub async fn children_metrics(self) -> Option<Vec<ElementMetrics>> {
        self.get(ops::children_metrics()).await
    }
    pub async fn query_all_metrics(self, selector: &str) -> Option<Vec<ElementMetrics>> {
        self.get(ops::query_all_metrics(selector)).await
    }
    pub async fn count(self, selector: &str) -> usize {
        self.get(ops::count(selector)).await.unwrap_or(0)
    }
    /// `getComputedStyle(el).getPropertyValue(prop)`.
    pub async fn computed_style(self, prop: &str) -> Option<String> {
        self.get(ops::computed_styles(&[prop]))
            .await
            .and_then(|mut values| values.pop())
    }
    pub async fn computed_styles(self, props: &[&str]) -> Option<Vec<String>> {
        self.get(ops::computed_styles(props)).await
    }
    pub async fn is_connected(self) -> bool {
        self.get(ops::is_connected()).await.unwrap_or(false)
    }
    pub async fn is_active_element(self) -> bool {
        self.get(ops::is_active_element()).await.unwrap_or(false)
    }
    pub async fn contains_active_element(self) -> bool {
        self.get(ops::contains_active_element())
            .await
            .unwrap_or(false)
    }
    pub async fn contains(self, other: NodeRef) -> bool {
        self.get(ops::contains(other)).await.unwrap_or(false)
    }
    pub async fn matches(self, selector: &str) -> bool {
        self.get(ops::matches(selector)).await.unwrap_or(false)
    }
    pub async fn has_class(self, name: &str) -> bool {
        self.get(ops::has_class(name)).await.unwrap_or(false)
    }
    pub async fn attr(self, name: &str) -> Option<String> {
        self.get(ops::attr(name)).await
    }
    pub async fn value(self) -> Option<String> {
        self.get(ops::value()).await
    }
    pub async fn text(self) -> Option<String> {
        self.get(ops::text()).await
    }
    pub async fn has_pointer_capture(self, pointer_id: i32) -> bool {
        self.get(ops::has_pointer_capture(pointer_id))
            .await
            .unwrap_or(false)
    }

    // ---- writes ----
    /// `el.focus()`.
    pub fn focus(self) {
        self.run(ops::focus(false))
    }
    /// `el.focus({ preventScroll: true })`.
    pub fn focus_prevent_scroll(self) {
        self.run(ops::focus(true))
    }
    pub fn blur(self) {
        self.run(ops::blur())
    }
    pub fn click(self) {
        self.run(ops::click())
    }
    pub fn scroll_into_view(self, options: ScrollIntoViewOptions) {
        self.run(ops::scroll_into_view(options))
    }
    pub fn scroll_to(self, left: Option<f64>, top: Option<f64>, behavior: ScrollBehavior) {
        self.run(ops::scroll_to(left, top, behavior))
    }
    pub fn scroll_by(self, left: f64, top: f64, behavior: ScrollBehavior) {
        self.run(ops::scroll_by(left, top, behavior))
    }
    pub fn set_scroll_left(self, left: f64) {
        self.run(ops::set_scroll_left(left))
    }
    pub fn set_scroll_top(self, top: f64) {
        self.run(ops::set_scroll_top(top))
    }
    pub fn add_scroll(self, left: f64, top: f64) {
        self.run(ops::add_scroll(left, top))
    }
    pub fn add_class(self, name: &str) {
        self.run(ops::add_class(&[name]))
    }
    pub fn remove_class(self, name: &str) {
        self.run(ops::remove_class(&[name]))
    }
    pub fn toggle_class(self, name: &str, on: bool) {
        self.run(ops::toggle_class(name, on))
    }
    pub fn set_attr(self, name: &str, value: &str) {
        self.run(ops::set_attr(name, value))
    }
    pub fn remove_attr(self, name: &str) {
        self.run(ops::remove_attr(name))
    }
    /// `el.dataset[name] = value` / `delete el.dataset[name]`.
    pub fn set_data(self, name: &str, value: Option<&str>) {
        self.run(ops::set_data(name, value))
    }
    /// `el.style.setProperty(name, value)`.
    pub fn set_style(self, name: &str, value: &str) {
        self.run(ops::set_style(name, Some(value)))
    }
    /// `el.style.removeProperty(name)`.
    pub fn remove_style(self, name: &str) {
        self.run(ops::set_style(name, None))
    }
    pub fn set_value(self, value: &str) {
        self.run(ops::set_value(value))
    }
    pub fn select(self) {
        self.run(ops::select())
    }
    pub fn set_pointer_capture(self, pointer_id: i32) {
        self.run(ops::set_pointer_capture(pointer_id))
    }
    pub fn release_pointer_capture(self, pointer_id: i32) {
        self.run(ops::release_pointer_capture(pointer_id))
    }
}

/// The place of an answer in a [`Batch`].
pub struct Slot<T> {
    index: usize,
    answer: PhantomData<fn() -> T>,
}

impl<T> Clone for Slot<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Slot<T> {}

/// Several operations run in **one task** of the page, in order, with no layout pass painted in between: what a
/// `useLayoutEffect` did when it toggled a class, measured, and toggled it back.
///
/// ```ignore
/// let mut batch = Batch::new();
/// batch.push(row, ops::add_class(&["fit-measuring"]));
/// let normal = batch.push(row, ops::children_metrics());
/// batch.push(row, ops::add_class(&["fit-compact"]));
/// let compact = batch.push(row, ops::children_metrics());
/// batch.push(row, ops::remove_class(&["fit-measuring"]));
/// let Some(done) = batch.run().await else { return };
/// let (normal, compact) = (done.get(normal), done.get(compact));
/// ```
#[derive(Default)]
pub struct Batch {
    calls: Vec<(NodeRef, &'static str, Value)>,
}

impl Batch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `op` on `node`; the slot gives its answer after [`Batch::run`].
    pub fn push<T>(&mut self, node: NodeRef, op: Op<T>) -> Slot<T> {
        self.calls.push((node, op.name, op.args));
        Slot {
            index: self.calls.len() - 1,
            answer: PhantomData,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// Run everything and wait for the answers. `None` when there is no page.
    pub async fn run(self) -> Option<BatchAnswers> {
        let eval = run_calls(&self.calls)?;
        let answers: Vec<Value> = eval.join().await.ok()?;
        Some(BatchAnswers { answers })
    }

    /// Run everything without waiting (a batch of writes).
    pub fn run_detached(self) {
        let _ = run_calls(&self.calls);
    }
}

/// The answers of a [`Batch`].
pub struct BatchAnswers {
    answers: Vec<Value>,
}

impl BatchAnswers {
    /// The answer of one read: `None` when its element was not in the page.
    pub fn get<T: DeserializeOwned>(&self, slot: Slot<T>) -> Option<T> {
        let answer = self.answers.get(slot.index)?;
        if answer.is_null() {
            return None;
        }
        serde_json::from_value(answer.clone()).ok()
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------------------------

/// What a listener learns about `event.target`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DomTarget {
    /// Lower-case tag name; `"#window"` / `"#document"` for those; `""` when the target is not an element.
    pub tag: String,
    /// `input.type` for an `<input>`, else `""`.
    pub input_type: String,
    /// The target takes typed text (`isEditable` of input/keyboard.ts): a text-like `<input>`, a `<textarea>`, a
    /// contenteditable element.
    pub editable: bool,
    handle: u32,
    /// The `data-ref` of the closest ancestor (or the target itself) that has one.
    pub node_ref: Option<String>,
    /// The `data-focus-key` of the closest ancestor (or the target itself) that has one.
    pub focus_key: Option<String>,
    pub id: String,
    pub class_name: String,
    /// The target is inside a `[role="dialog"]`.
    pub in_dialog: bool,
}

impl DomTarget {
    /// `event.target instanceof HTMLInputElement`.
    pub fn is_input(&self) -> bool {
        self.tag == "input"
    }

    /// `event.target instanceof HTMLTextAreaElement`.
    pub fn is_textarea(&self) -> bool {
        self.tag == "textarea"
    }

    /// The target element itself, to act on later (`event.target.blur()`, `input.focus()`); `None` when the target
    /// was not an element.
    pub fn node(&self) -> Option<NodeRef> {
        (self.handle != 0).then(|| NodeRef::from_base(Base::Handle(self.handle)))
    }

    /// The closest element this code gave a ref to (`event.target.closest('[data-ref]')`).
    pub fn ref_node(&self) -> Option<NodeRef> {
        self.node_ref.as_deref().and_then(NodeRef::from_attr)
    }
}

/// A DOM event as a listener of this module gets it: the fields the renderer read off `KeyboardEvent`,
/// `PointerEvent`, `MouseEvent`, `WheelEvent`, `MediaQueryListEvent`, `AnimationEvent`, ... Fields an event type
/// does not have are their default (`""`, `0`, `false`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DomEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    // keyboard
    pub key: String,
    pub code: String,
    pub repeat: bool,
    pub ctrl_key: bool,
    pub shift_key: bool,
    pub alt_key: bool,
    pub meta_key: bool,
    pub is_composing: bool,
    // mouse / pointer
    pub button: i32,
    pub buttons: i32,
    pub client_x: f64,
    pub client_y: f64,
    pub page_x: f64,
    pub page_y: f64,
    pub screen_x: f64,
    pub screen_y: f64,
    pub movement_x: f64,
    pub movement_y: f64,
    pub offset_x: f64,
    pub offset_y: f64,
    /// `'mouse'`, `'touch'`, `'pen'`; `""` for events that are not pointer events.
    pub pointer_type: String,
    pub pointer_id: i32,
    pub is_primary: bool,
    pub pressure: f64,
    // wheel
    pub delta_x: f64,
    pub delta_y: f64,
    pub delta_mode: i32,
    pub time_stamp: f64,
    /// `MediaQueryListEvent.matches`.
    pub matches: bool,
    pub animation_name: String,
    pub property_name: String,
    pub elapsed_time: f64,
    /// `PageTransitionEvent.persisted`.
    pub persisted: bool,
    pub target: DomTarget,
    /// `event.target === event.currentTarget`.
    pub current_is_target: bool,
    /// `document.hasFocus()` when the event was raised.
    pub has_focus: bool,
    /// `document.visibilityState === 'hidden'` when the event was raised.
    pub hidden: bool,
    /// `GamepadEvent.gamepad` (`gamepadconnected` / `gamepaddisconnected`).
    pub gamepad: Option<GamepadInfo>,
}

impl DomEvent {
    /// `event.ctrlKey || event.metaKey || event.altKey`.
    pub fn has_modifier(&self) -> bool {
        self.ctrl_key || self.meta_key || self.alt_key
    }
}

/// `GamepadEvent.gamepad`, as far as the renderer read it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GamepadInfo {
    pub index: u32,
    pub id: String,
    pub mapping: String,
}

/// What a [`listen_sync`] listener answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventReply {
    /// `event.preventDefault()`.
    pub prevent_default: bool,
    /// `event.stopPropagation()`.
    pub stop_propagation: bool,
}

impl EventReply {
    /// Nothing: the event goes on as usual.
    pub const NONE: Self = Self {
        prevent_default: false,
        stop_propagation: false,
    };
    /// `event.preventDefault()`.
    pub const PREVENT_DEFAULT: Self = Self {
        prevent_default: true,
        stop_propagation: false,
    };
    /// `event.stopPropagation()`.
    pub const STOP_PROPAGATION: Self = Self {
        prevent_default: false,
        stop_propagation: true,
    };
    /// Both.
    pub const PREVENT_AND_STOP: Self = Self {
        prevent_default: true,
        stop_propagation: true,
    };
}

/// The third argument of `addEventListener`, plus what this bridge adds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListenOptions {
    /// `{ capture: true }`.
    pub capture: bool,
    /// `{ once: true }`.
    pub once: bool,
    /// Only events whose target is the element itself (`if (event.target !== event.currentTarget) return`).
    pub self_only: bool,
    /// Deliver at most one event per animation frame, the newest (scroll, resize, pointermove: they arrive faster
    /// than they are used, and every delivery is a message). Not for [`listen_sync`].
    pub frame: bool,
}

impl ListenOptions {
    pub const DEFAULT: Self = Self {
        capture: false,
        once: false,
        self_only: false,
        frame: false,
    };
    /// `{ capture: true }`.
    pub const CAPTURE: Self = Self {
        capture: true,
        ..Self::DEFAULT
    };
    /// At most one event per animation frame.
    pub const FRAME: Self = Self {
        frame: true,
        ..Self::DEFAULT
    };
    /// Capture phase, at most one event per animation frame.
    pub const CAPTURE_FRAME: Self = Self {
        capture: true,
        frame: true,
        ..Self::DEFAULT
    };
    /// Only when the element itself is the target.
    pub const SELF_ONLY: Self = Self {
        self_only: true,
        ..Self::DEFAULT
    };
}

fn start_listener(
    target: NodeRef,
    event: &str,
    options: ListenOptions,
    sync: bool,
    mut handler: impl FnMut(&DomEvent) -> EventReply + 'static,
) -> Unsubscribe {
    let id = register(move |data| match serde_json::from_value::<DomEvent>(data) {
        Ok(event) => handler(&event),
        Err(err) => {
            tracing::warn!("[playout:dom] unreadable event: {err}");
            EventReply::NONE
        }
    });
    let js_options = json!({
        "capture": options.capture,
        "once": options.once,
        "selfOnly": options.self_only,
        "frame": options.frame && !sync,
        "sync": sync,
    });
    let _ = eval(format!(
        "window.__po.listen({id}, {}, {}, {});",
        to_json(&target.descriptor()),
        to_json(&event),
        to_json(&js_options)
    ));
    stopper(id)
}

/// `target.addEventListener(event, handler, options)`: the handler is told about each event after the fact (it
/// cannot prevent the default action; the listener is passive). Returns the function that removes the listener:
/// call it where the original called `removeEventListener`.
///
/// The element must be in the page when this is called: register from an effect (`use_mount`,
/// `use_effect_with`), not during render.
pub fn listen(
    target: NodeRef,
    event: &str,
    options: ListenOptions,
    mut handler: impl FnMut(&DomEvent) + 'static,
) -> Unsubscribe {
    start_listener(target, event, options, false, move |event| {
        handler(event);
        EventReply::NONE
    })
}

/// Like [`listen`], but the page waits for the handler's answer, so it can `preventDefault()` /
/// `stopPropagation()`: for keys, mouse buttons, wheel, context menu. The handler runs *inside* the page's event
/// dispatch: keep it short, and remember that DOM writes it issues are applied after it returns (reads cannot be
/// awaited in it at all: start a task for those).
///
/// Costs a blocking round trip per event: never for `pointermove`, `scroll` or `resize`.
pub fn listen_sync(
    target: NodeRef,
    event: &str,
    options: ListenOptions,
    handler: impl FnMut(&DomEvent) -> EventReply + 'static,
) -> Unsubscribe {
    start_listener(target, event, options, true, handler)
}

// ---------------------------------------------------------------------------------------------------------------
// Observers, media queries, frames, gamepads
// ---------------------------------------------------------------------------------------------------------------

/// One entry of a `ResizeObserver` callback.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ResizeEntry {
    /// `entry.contentRect.width` / `.height`.
    pub width: f64,
    pub height: f64,
    /// `entry.borderBoxSize[0]`.
    pub border_width: f64,
    pub border_height: f64,
    /// The observed element's own `data-ref`.
    pub node_ref: Option<String>,
    /// The observed element's `dataset`.
    pub data: HashMap<String, String>,
}

fn start_resize_observer(
    target: NodeRef,
    selector: Option<&str>,
    mut handler: impl FnMut(&[ResizeEntry]) + 'static,
) -> Unsubscribe {
    let id = register(move |data| {
        if let Ok(entries) = serde_json::from_value::<Vec<ResizeEntry>>(data) {
            handler(&entries);
        }
        EventReply::NONE
    });
    let _ = eval(format!(
        "window.__po.observeResize({id}, {}, {});",
        to_json(&target.descriptor()),
        to_json(&selector)
    ));
    stopper(id)
}

/// `new ResizeObserver(handler).observe(el)`; the returned function is `observer.disconnect()`. As in the browser,
/// the handler is called once right after observing starts. Register from an effect.
///
/// (A component that only needs its own element's size can use Dioxus' `onresize` handler instead.)
pub fn observe_resize(
    target: NodeRef,
    handler: impl FnMut(&[ResizeEntry]) + 'static,
) -> Unsubscribe {
    start_resize_observer(target, None, handler)
}

/// One observer on every `target.querySelectorAll(selector)` element that is in the page now
/// (`for (const tab of strip.querySelectorAll('[data-tab-id]')) observer.observe(tab)`).
pub fn observe_resize_all(
    target: NodeRef,
    selector: &str,
    handler: impl FnMut(&[ResizeEntry]) + 'static,
) -> Unsubscribe {
    start_resize_observer(target, Some(selector), handler)
}

/// `window.matchMedia(query).matches`, now. `false` when there is no page.
pub async fn match_media(query: &str) -> bool {
    install();
    let Some(eval) = eval(format!(
        "return window.matchMedia({}).matches;",
        to_json(&query)
    )) else {
        return false;
    };
    eval.join::<bool>().await.unwrap_or(false)
}

/// `matchMedia(query).addEventListener('change', ...)`: `handler(matches)` on every change. The current value
/// comes from [`match_media`].
pub fn watch_media(query: &str, mut handler: impl FnMut(bool) + 'static) -> Unsubscribe {
    let id = register(move |data| {
        if let Some(matches) = data.get("matches").and_then(Value::as_bool) {
            handler(matches);
        }
        EventReply::NONE
    });
    let _ = eval(format!("window.__po.media({id}, {});", to_json(&query)));
    stopper(id)
}

/// `Gamepad.buttons[i]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GamepadButton {
    pub pressed: bool,
    pub value: f64,
}

/// A `Gamepad` as `navigator.getGamepads()` showed it at one moment.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GamepadSnapshot {
    pub index: u32,
    pub id: String,
    pub connected: bool,
    /// `'standard'` or `''`.
    pub mapping: String,
    pub timestamp: f64,
    pub buttons: Vec<GamepadButton>,
    pub axes: Vec<f64>,
    /// The pad has a `vibrationActuator` that can `playEffect`.
    pub can_rumble: bool,
}

/// One tick of [`animation_frames`] / [`gamepad_frames`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Frame {
    /// The frame's timestamp (`performance.now()` of the page, ms).
    pub now: f64,
    /// `document.hasFocus()`.
    pub has_focus: bool,
    /// `document.visibilityState === 'hidden'`.
    pub hidden: bool,
    /// `navigator.getGamepads()` (gaps are `None`); empty unless asked for.
    pub pads: Vec<Option<GamepadSnapshot>>,
}

fn start_frames(options: Value, mut handler: impl FnMut(&Frame) + 'static) -> Unsubscribe {
    let id = register(move |data| {
        if let Ok(frame) = serde_json::from_value::<Frame>(data) {
            handler(&frame);
        }
        EventReply::NONE
    });
    let _ = eval(format!(
        "window.__po.frames({id}, {});",
        to_json(&options)
    ));
    stopper(id)
}

/// A `requestAnimationFrame` loop: `handler(frame)` once per painted frame until the returned function is called
/// (`cancelAnimationFrame`). Like the browser's, it does not tick while the window is hidden.
pub fn animation_frames(handler: impl FnMut(&Frame) + 'static) -> Unsubscribe {
    start_frames(json!({}), handler)
}

/// [`animation_frames`] with `navigator.getGamepads()` read in each frame ([`Frame::pads`]): what input/gamepad.ts
/// polled.
pub fn gamepad_frames(handler: impl FnMut(&Frame) + 'static) -> Unsubscribe {
    start_frames(json!({ "pads": true }), handler)
}

/// The same reading on a `setInterval(interval_ms)` instead of animation frames (a page that is never painted).
pub fn gamepad_interval(interval_ms: u32, handler: impl FnMut(&Frame) + 'static) -> Unsubscribe {
    start_frames(json!({ "pads": true, "interval": interval_ms.max(1) }), handler)
}

/// `requestAnimationFrame(callback)`: once, with the frame's timestamp. Calling the returned function before the
/// frame is `cancelAnimationFrame`.
pub fn request_animation_frame(callback: impl FnOnce(f64) + 'static) -> Unsubscribe {
    let mut callback = Some(callback);
    let own_id = Rc::new(Cell::new(0u64));
    let id = {
        let own_id = own_id.clone();
        register(move |data| {
            // One-shot: the handler forgets itself.
            BRIDGE.with(|bridge| bridge.handlers.borrow_mut().remove(&own_id.get()));
            if let Some(callback) = callback.take() {
                callback(data.get("now").and_then(Value::as_f64).unwrap_or(0.0));
            }
            EventReply::NONE
        })
    };
    own_id.set(id);
    let _ = eval(format!("window.__po.frames({id}, {{ once: true }});"));
    stopper(id)
}

/// Wait for the next animation frame; answers its timestamp (`None` when there is no page).
pub async fn next_frame() -> Option<f64> {
    install();
    let eval = eval("return await new Promise((resolve) => requestAnimationFrame(resolve));".into())?;
    eval.join::<f64>().await.ok()
}

/// `navigator.getGamepads()`, now.
pub async fn gamepads() -> Vec<Option<GamepadSnapshot>> {
    install();
    let Some(eval) = eval("return window.__po.pads();".into()) else {
        return Vec::new();
    };
    eval.join().await.unwrap_or_default()
}

/// `pad.vibrationActuator.playEffect('dual-rumble', { duration, weakMagnitude, strongMagnitude })` on the pad at
/// `index`; nothing when it has no actuator.
pub fn rumble(index: u32, duration_ms: f64, weak_magnitude: f64, strong_magnitude: f64) {
    install();
    let _ = eval(format!(
        "window.__po.rumble({index}, {}, {}, {});",
        to_json(&duration_ms),
        to_json(&weak_magnitude),
        to_json(&strong_magnitude)
    ));
}

/// `BatteryManager`'s level and charging state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BatteryState {
    /// 0..1.
    pub level: f64,
    pub charging: bool,
}

/// `navigator.getBattery()` with its `levelchange` / `chargingchange` listeners: `handler` gets the state once it
/// is known and after every change. Nothing ever arrives where the page has no battery API.
pub fn watch_battery(mut handler: impl FnMut(BatteryState) + 'static) -> Unsubscribe {
    let id = register(move |data| {
        if let Ok(state) = serde_json::from_value::<BatteryState>(data) {
            handler(state);
        }
        EventReply::NONE
    });
    let _ = eval(format!("window.__po.battery({id});"));
    stopper(id)
}

/// `window.innerWidth`, `devicePixelRatio`, `document.hasFocus()` and friends, in one answer.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WindowInfo {
    pub inner_width: f64,
    pub inner_height: f64,
    pub device_pixel_ratio: f64,
    pub has_focus: bool,
    pub hidden: bool,
    pub user_agent: String,
    pub language: String,
    pub scroll_x: f64,
    pub scroll_y: f64,
}

/// The window's size, pixel ratio, focus and visibility, now. `None` when there is no page.
pub async fn window_info() -> Option<WindowInfo> {
    install();
    eval("return window.__po.windowInfo();".into())?
        .join()
        .await
        .ok()
}

/// `await document.fonts.ready`.
pub async fn fonts_ready() {
    install();
    if let Some(eval) = eval("if (document.fonts) await document.fonts.ready; return true;".into()) {
        let _ = eval.join::<bool>().await;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The escape hatch
// ---------------------------------------------------------------------------------------------------------------

/// Run a script in the page and read its `return` value: for a DOM algorithm that has to read and write layout in
/// one go and that no helper above covers (UI_PORTING.md "DOM-JS" lists the rules: the script is a `const` next to
/// its caller, a transliteration of the TypeScript it replaces, and takes all its input through `args`).
///
/// In the script: `args` is the argument (JSON), `po` is the bridge (`po.node(args.el)` resolves a [`NodeRef`]
/// passed in `args`), `await` works. `None` when there is no page, the script throws, or its value does not
/// deserialize as `T`.
pub async fn js<T: DeserializeOwned>(script: &'static str, args: impl Serialize) -> Option<T> {
    install();
    let eval = eval(format!(
        "const po = window.__po; const args = {};\n{script}",
        to_json(&args)
    ))?;
    let value: Value = eval.join().await.ok()?;
    decode(value)
}

/// [`js`] without waiting for an answer.
pub fn js_run(script: &'static str, args: impl Serialize) {
    install();
    let _ = eval(format!(
        "const po = window.__po; const args = {};\n{script}",
        to_json(&args)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ui_test;

    #[test]
    fn refs_are_distinct_and_print_as_their_attribute() {
        let a = NodeRef::new();
        let b = NodeRef::new();
        assert_ne!(a, b);
        assert_eq!(NodeRef::from_attr(&a.to_string()), Some(a));
        assert_eq!(NodeRef::html().to_string(), "");
        assert_eq!(NodeRef::from_attr("x"), None);
    }

    #[test]
    fn a_ref_describes_how_the_page_finds_it() {
        let node = NodeRef::query_document("[data-x=\"1\"]")
            .closest(".settings__content")
            .parent();
        assert_eq!(
            serde_json::to_value(node).unwrap(),
            json!({ "b": { "q": "[data-x=\"1\"]" }, "p": [["c", ".settings__content"], ["p", null]] })
        );
        assert_eq!(serde_json::to_value(NodeRef::window()).unwrap(), json!({ "b": "w", "p": [] }));
    }

    #[test]
    fn css_escape_quotes_what_would_end_the_string() {
        assert_eq!(css_escape("card:row:a\"b\\c"), "card:row:a\\\"b\\\\c");
    }

    #[test]
    fn events_read_the_fields_the_page_sends() {
        let event: DomEvent = serde_json::from_value(json!({
            "type": "keydown", "key": "ArrowUp", "ctrlKey": true, "repeat": false,
            "target": { "tag": "input", "inputType": "text", "editable": true, "handle": 4, "nodeRef": "n7" },
            "currentIsTarget": false
        }))
        .unwrap();
        assert_eq!(event.event_type, "keydown");
        assert!(event.has_modifier());
        assert!(event.target.is_input() && event.target.editable);
        assert!(event.target.node().is_some());
        assert_eq!(event.target.ref_node(), NodeRef::from_attr("n7"));
    }

    #[test]
    fn without_a_page_reads_are_none_and_writes_do_nothing() {
        ui_test(async {
            let node = NodeRef::new();
            node.focus();
            node.add_class("x");
            assert_eq!(node.rect().await, None);
            assert!(!node.exists().await);
            assert!(!match_media("(prefers-reduced-motion: reduce)").await);
            let stop = listen(NodeRef::window(), "resize", ListenOptions::FRAME, |_| {});
            stop();
            let mut batch = Batch::new();
            let slot = batch.push(node, ops::metrics());
            assert!(batch.run().await.is_none());
            let _ = slot;
        });
    }
}
