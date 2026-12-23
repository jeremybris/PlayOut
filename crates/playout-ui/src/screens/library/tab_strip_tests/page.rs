//! The page the tab strip's tests run in: what jsdom with a fake layout was for TabStrip.test.tsx and
//! TabStrip.icons.test.tsx.
//!
//! A headless window renders the component; this module plays the page behind `crate::dom` for it (a Dioxus
//! `Document`): it finds elements in the rendered tree, answers measurements from the test's [`Layout`], keeps scroll
//! positions and the classes and styles written to elements, and sends events to the listeners (capture, bubble, then
//! the component handlers, which the real page hears at its root, then `window`). As jsdom, it has no `ResizeObserver`:
//! one is told only when a test says so.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::sync::Once;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use dioxus::core::{
    AttributeValue, DynamicNode, ElementId, NoOpMutations, ScopeId, TemplateAttribute,
    TemplateNode, VNode, VirtualDom,
};
use dioxus::document::{Document, Eval, EvalError, Evaluator};
use dioxus::html::{
    set_event_converter, PlatformEventData, SerializedHtmlEventConverter, SerializedMouseData,
    SerializedPointerData,
};
use dioxus::prelude::*;
use serde_json::{json, Value};

use crate::dom::EventReply;
use crate::screens::library::use_tab_scroll::LAST_REPLY;

// ---- the rendered tree -------------------------------------------------------------------------------------------

/// One rendered element.
#[derive(Debug, Clone, Default)]
pub struct El {
    pub tag: String,
    /// Attributes, as rendered; absent when false or not set.
    attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    id: Option<ElementId>,
}

#[derive(Debug, Clone)]
pub enum Node {
    El(El),
    Text(String),
}

impl El {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// A class the component rendered (see [`Page::has_class`] for the ones written to the element).
    pub fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|classes| classes.split_whitespace().any(|c| c == class))
    }

    /// `textContent`.
    pub fn text(&self) -> String {
        self.children
            .iter()
            .map(|child| match child {
                Node::El(el) => el.text(),
                Node::Text(text) => text.clone(),
            })
            .collect()
    }

    /// `children`.
    pub fn elements(&self) -> impl Iterator<Item = &El> {
        self.children.iter().filter_map(|child| match child {
            Node::El(el) => Some(el),
            Node::Text(_) => None,
        })
    }

    /// `querySelectorAll` for a list of `.class`, `[attr]` and `[attr="value"]`.
    pub fn all(&self, selector: &str) -> Vec<&El> {
        let mut found = Vec::new();
        for el in self.elements() {
            if el.matches(selector) {
                found.push(el);
            }
            found.extend(el.all(selector));
        }
        found
    }

    /// `querySelector`.
    pub fn first(&self, selector: &str) -> Option<&El> {
        self.all(selector).into_iter().next()
    }

    fn matches(&self, selector: &str) -> bool {
        selector.split(", ").any(|one| {
            if let Some(class) = one.strip_prefix('.') {
                return self.has_class(class);
            }
            let inner = one
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
                .unwrap_or_else(|| panic!("a selector this page does not know: {one}"));
            match inner.split_once('=') {
                Some((name, value)) => self.attr(name) == Some(value.trim_matches('"')),
                None => self.attr(inner).is_some(),
            }
        })
    }

    /// Its `data-ref`: who it is for the page.
    fn node_ref(&self) -> Option<&str> {
        self.attr("data-ref")
    }

    /// The elements from `self` down to the one `data-ref` names.
    fn path_to<'a>(&'a self, node_ref: &str, path: &mut Vec<&'a El>) -> bool {
        path.push(self);
        if self.node_ref() == Some(node_ref) || self.elements().any(|el| el.path_to(node_ref, path))
        {
            return true;
        }
        path.pop();
        false
    }
}

// ---- the page ----------------------------------------------------------------------------------------------------

/// The numbers of one element's box, in pixels.
#[derive(Debug, Clone, Copy, Default)]
pub struct Layout {
    pub client_width: f64,
    pub client_height: f64,
    pub scroll_width: f64,
    pub offset_width: f64,
    pub offset_left: f64,
    pub padding_left: f64,
}

/// The fake layout: the box of an element, given the whole tree.
type LayoutOf = Rc<dyn Fn(&El, &El) -> Layout>;

struct Listener {
    id: u64,
    /// The element's `data-ref`; `None` is `window`.
    node: Option<String>,
    event: String,
    capture: bool,
    sync: bool,
}

#[derive(Default)]
struct Answer {
    value: Option<Value>,
    waker: Option<Waker>,
}

#[derive(Default)]
struct State {
    tree: El,
    jobs: VecDeque<(String, Rc<RefCell<Answer>>)>,
    messages: VecDeque<Value>,
    channel: Option<Waker>,
    listeners: Vec<Listener>,
    scroll_left: HashMap<String, f64>,
    scroll_top: HashMap<String, f64>,
    /// The `top` of every `scrollTo` that had one.
    scrolled_to: Vec<f64>,
    /// The ids of the resize observers: told only by [`Page::tell_resize_observers`].
    resize_observers: Vec<u64>,
    /// Classes added to (true) or taken off (false) an element.
    classes: HashMap<(String, String), bool>,
    styles: HashMap<(String, String), String>,
}

/// `window` as crate::dom reaches it.
struct FakePage {
    state: Rc<RefCell<State>>,
    layout: LayoutOf,
    owner: dioxus::signals::Owner,
}

impl Document for FakePage {
    fn eval(&self, js: String) -> Eval {
        let evaluator: Box<dyn Evaluator> = if js.starts_with("window.__po.attach(") {
            Box::new(Channel(self.state.clone()))
        } else {
            let answer = Rc::new(RefCell::new(Answer::default()));
            self.state.borrow_mut().jobs.push_back((js, answer.clone()));
            Box::new(Job(answer))
        };
        Eval::new(self.owner.insert(evaluator))
    }
}

/// The page's side of the channel that carries events to `crate::dom`.
struct Channel(Rc<RefCell<State>>);

impl Evaluator for Channel {
    fn send(&self, _data: Value) -> Result<(), EvalError> {
        Err(EvalError::Unsupported)
    }
    fn poll_recv(&mut self, context: &mut Context<'_>) -> Poll<Result<Value, EvalError>> {
        let mut state = self.0.borrow_mut();
        match state.messages.pop_front() {
            Some(message) => Poll::Ready(Ok(message)),
            None => {
                state.channel = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
    fn poll_join(&mut self, _: &mut Context<'_>) -> Poll<Result<Value, EvalError>> {
        Poll::Pending
    }
}

/// A script whose answer comes when the page gets to it.
struct Job(Rc<RefCell<Answer>>);

impl Evaluator for Job {
    fn send(&self, _data: Value) -> Result<(), EvalError> {
        Err(EvalError::Unsupported)
    }
    fn poll_recv(&mut self, _: &mut Context<'_>) -> Poll<Result<Value, EvalError>> {
        Poll::Ready(Err(EvalError::Finished))
    }
    fn poll_join(&mut self, context: &mut Context<'_>) -> Poll<Result<Value, EvalError>> {
        let mut answer = self.0.borrow_mut();
        match answer.value.take() {
            Some(value) => Poll::Ready(Ok(value)),
            None => {
                answer.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// The arguments of `prefix(..);`, read as JSON.
fn arguments(script: &str, prefix: &str) -> Option<Vec<Value>> {
    let inner = script.strip_prefix(prefix)?.trim_end();
    let inner = inner.strip_suffix(';').unwrap_or(inner).strip_suffix(')')?;
    serde_json::from_str(&format!("[{inner}]")).ok()
}

impl State {
    /// `po.node(target)`.
    fn resolve(&self, target: &Value) -> Option<El> {
        let mut el = {
            let node_ref = target["b"]["r"].as_str()?;
            let mut path = Vec::new();
            self.tree.path_to(node_ref, &mut path);
            (*path.last()?).clone()
        };
        for step in target["p"].as_array().into_iter().flatten() {
            assert_eq!(step[0], "q", "a step this page does not know: {step}");
            el = el.first(step[1].as_str()?)?.clone();
        }
        Some(el)
    }

    fn post(&mut self, id: u64, data: Value) {
        self.messages.push_back(json!([id, data]));
        if let Some(waker) = self.channel.take() {
            waker.wake();
        }
    }

    fn has_class(&self, el: &El, class: &str) -> bool {
        let written = el
            .node_ref()
            .and_then(|node| self.classes.get(&(node.to_string(), class.to_string())));
        written.copied().unwrap_or_else(|| el.has_class(class))
    }

    /// `el.scrollLeft = left`: clamped, snapped to whole pixels as Chromium does, and told to its scroll listeners.
    fn scroll(&mut self, node: &str, left: f64, layout: &Layout) {
        let max = (layout.scroll_width - layout.client_width).max(0.0);
        self.scroll_left
            .insert(node.to_string(), left.max(0.0).min(max).round());
        let told: Vec<u64> = self
            .listeners
            .iter()
            .filter(|l| l.event == "scroll" && l.node.as_deref() == Some(node))
            .map(|l| l.id)
            .collect();
        for id in told {
            self.post(id, json!({ "type": "scroll" }));
        }
    }

    /// `getComputedStyle(el).getPropertyValue(name)`, as jsdom knows it: the element's own `style`, else `""`.
    fn computed_style(&self, el: &El, name: &str) -> String {
        let written = el
            .node_ref()
            .and_then(|node| self.styles.get(&(node.to_string(), name.to_string())));
        if let Some(value) = written {
            return value.clone();
        }
        let own = el.attr("style").unwrap_or_default();
        own.split(';')
            .filter_map(|declaration| declaration.split_once(':'))
            .find(|(property, _)| property.trim() == name)
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_default()
    }

    /// One call of `po.run`.
    fn op(&mut self, call: &Value, layout_of: &LayoutOf) -> Value {
        let Some(el) = self.resolve(&call[0]) else {
            return Value::Null;
        };
        let node = el.node_ref().unwrap_or_default().to_string();
        let layout = layout_of(&el, &self.tree);
        let left = self.scroll_left.get(&node).copied().unwrap_or(0.0);
        let args = &call[2];
        match call[1].as_str().unwrap_or_default() {
            "exists" => json!(true),
            "hasClass" => json!(self.has_class(&el, args["name"].as_str().unwrap_or_default())),
            "metrics" => json!({
                "clientWidth": layout.client_width,
                "clientHeight": layout.client_height,
                "scrollWidth": layout.scroll_width,
                "scrollLeft": left,
                "scrollTop": self.scroll_top.get(&node).copied().unwrap_or(0.0),
                "offsetWidth": layout.offset_width,
                "offsetLeft": layout.offset_left,
                "paddingLeft": layout.padding_left,
            }),
            // Everything stands at the page's left edge.
            "rect" => json!({ "left": 0, "width": layout.client_width }),
            "style" => args["props"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|name| self.computed_style(&el, name.as_str().unwrap_or_default()))
                .collect(),
            name @ ("setScroll" | "scrollTo") => {
                if let Some(top) = args["top"].as_f64() {
                    self.scroll_top.insert(node.clone(), top);
                    if name == "scrollTo" {
                        self.scrolled_to.push(top);
                    }
                }
                self.scroll(&node, args["left"].as_f64().unwrap_or(left), &layout);
                Value::Null
            }
            "addScroll" => {
                let by = args["left"].as_f64().unwrap_or(0.0);
                self.scroll(&node, left + by, &layout);
                Value::Null
            }
            name @ ("addClass" | "removeClass") => {
                for class in args["names"].as_array().into_iter().flatten() {
                    let class = class.as_str().unwrap_or_default().to_string();
                    self.classes
                        .insert((node.clone(), class), name == "addClass");
                }
                Value::Null
            }
            "setStyle" => {
                let key = (node, args["name"].as_str().unwrap_or_default().to_string());
                self.styles
                    .insert(key, args["value"].as_str().unwrap_or_default().to_string());
                Value::Null
            }
            // The rest (scrollIntoView, pointer capture, the focus engine's marks) shows nowhere here.
            _ => Value::Null,
        }
    }

    fn run_script(&mut self, script: &str, layout_of: &LayoutOf) -> Value {
        if let Some(calls) = arguments(script, "return window.__po.run(") {
            let calls = calls[0].as_array().cloned().unwrap_or_default();
            return calls.iter().map(|call| self.op(call, layout_of)).collect();
        }
        if let Some(args) = arguments(script, "window.__po.listen(") {
            let node = args[1]["b"]["r"].as_str().map(str::to_string);
            if node.is_none() && args[1]["b"] != "w" {
                return Value::Null;
            }
            self.listeners.push(Listener {
                id: args[0].as_u64().expect("a listener's id"),
                node,
                event: args[2].as_str().unwrap_or_default().to_string(),
                capture: args[3]["capture"] == true,
                sync: args[3]["sync"] == true,
            });
            return Value::Null;
        }
        if let Some(args) = arguments(script, "window.__po.observeResize(") {
            self.resize_observers.extend(args[0].as_u64());
            return Value::Null;
        }
        if let Some(args) = arguments(script, "window.__po.stop(") {
            self.resize_observers
                .retain(|id| args[0].as_u64() != Some(*id));
            self.listeners
                .retain(|listener| args[0].as_u64() != Some(listener.id));
            return Value::Null;
        }
        if script.contains("document.fonts") {
            return json!(true);
        }
        if script.contains("window.matchMedia(") {
            return json!(false);
        }
        Value::Null
    }
}

// ---- a window ----------------------------------------------------------------------------------------------------

/// Run a test body on a paused clock.
pub fn page_test(body: impl Future<Output = ()>) {
    static CONVERTER: Once = Once::new();
    CONVERTER.call_once(|| set_event_converter(Box::new(SerializedHtmlEventConverter)));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a tokio runtime for the test")
        .block_on(body);
}

/// What became of an event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dispatched {
    /// `event.defaultPrevented` (by a listener of `crate::dom`).
    pub default_prevented: bool,
    /// It bubbled out of the strip, to what is behind it.
    pub reached_host: bool,
}

/// A window with one component in it.
pub struct Page {
    dom: VirtualDom,
    state: Rc<RefCell<State>>,
    layout: LayoutOf,
}

impl Page {
    /// The window, with nothing rendered yet: set it up with [`Page::run`], then [`Page::render`].
    pub fn new(root: fn() -> Element, layout: impl Fn(&El, &El) -> Layout + 'static) -> Self {
        let layout: LayoutOf = Rc::new(layout);
        let state = Rc::new(RefCell::new(State::default()));
        let dom = VirtualDom::new(root);
        let page: Rc<dyn Document> = Rc::new(FakePage {
            state: state.clone(),
            layout: layout.clone(),
            owner: Default::default(),
        });
        dom.provide_root_context(page);
        Self { dom, state, layout }
    }

    /// `act(() => root.render(..))`, the first time.
    pub async fn render(&mut self) {
        self.dom.rebuild_in_place();
        self.settle().await;
    }

    /// Run `f` in the window (its signals, its stores).
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        self.dom.in_scope(ScopeId::ROOT, f)
    }

    /// Let effects, tasks, renders and the page's answers come through until nothing is due. The clock moves by a few
    /// milliseconds only.
    pub async fn settle(&mut self) {
        let mut quiet = 0;
        for _ in 0..500 {
            let work = tokio::time::timeout(Duration::from_millis(1), self.dom.wait_for_work());
            let rendered = work.await.is_ok();
            self.dom.render_immediate(&mut NoOpMutations);
            let answered = self.answer();
            quiet = if rendered || answered { 0 } else { quiet + 1 };
            if quiet == 3 {
                return;
            }
        }
        panic!("the window never comes to rest");
    }

    /// Run the scripts that wait, on the tree as it is rendered now.
    fn answer(&mut self) -> bool {
        let tree = self.render_tree();
        self.state.borrow_mut().tree = tree;
        let mut answered = false;
        loop {
            let Some((script, answer)) = self.state.borrow_mut().jobs.pop_front() else {
                return answered;
            };
            answered = true;
            let value = self.state.borrow_mut().run_script(&script, &self.layout);
            let waker = {
                let mut answer = answer.borrow_mut();
                answer.value = Some(value);
                answer.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    // ---- what is on it ----

    /// The rendered tree, under an element that stands for the host `<div>`.
    pub fn host(&self) -> El {
        self.render_tree()
    }

    pub fn find(&self, selector: &str) -> Option<El> {
        self.host().first(selector).cloned()
    }

    pub fn has_class(&self, el: &El, class: &str) -> bool {
        self.state.borrow().has_class(el, class)
    }

    /// `el.scrollLeft`.
    pub fn scroll_left(&self, el: &El) -> f64 {
        let node = el.node_ref().expect("an element with a ref");
        let state = self.state.borrow();
        state.scroll_left.get(node).copied().unwrap_or(0.0)
    }

    /// `el.scrollLeft = left`.
    pub async fn set_scroll_left(&mut self, el: &El, left: f64) {
        let layout = (self.layout)(el, &self.host());
        let node = el.node_ref().expect("an element with a ref").to_string();
        self.state.borrow_mut().scroll(&node, left, &layout);
        self.settle().await;
    }

    /// `el.scrollTop`.
    pub fn scroll_top(&self, el: &El) -> f64 {
        let node = el.node_ref().expect("an element with a ref");
        let state = self.state.borrow();
        state.scroll_top.get(node).copied().unwrap_or(0.0)
    }

    /// The position a test puts the viewport at; no scroll event comes of it.
    pub fn put_scroll_top(&self, el: &El, top: f64) {
        let node = el.node_ref().expect("an element with a ref").to_string();
        self.state.borrow_mut().scroll_top.insert(node, top);
    }

    /// The `top` of every `scrollTo` so far.
    pub fn scrolled_to(&self) -> Vec<f64> {
        self.state.borrow().scrolled_to.clone()
    }

    /// `observers.forEach((callback) => callback())`; then settle.
    pub async fn tell_resize_observers(&mut self) {
        let told = self.state.borrow().resize_observers.clone();
        for id in told {
            self.state.borrow_mut().post(id, json!([]));
        }
        self.settle().await;
    }

    /// `el.style.getPropertyValue(name)`.
    pub fn style(&self, el: &El, name: &str) -> String {
        let node = el.node_ref().expect("an element with a ref").to_string();
        let state = self.state.borrow();
        state
            .styles
            .get(&(node, name.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    // ---- events ----

    /// Send an event to the listeners of `node` (`None`: `window`) in one phase; what they answered.
    async fn tell(
        &mut self,
        node: Option<&str>,
        capture: bool,
        event: &str,
        data: &Value,
    ) -> EventReply {
        let told: Vec<(u64, bool)> = self
            .state
            .borrow()
            .listeners
            .iter()
            .filter(|l| l.node.as_deref() == node && l.event == event && l.capture == capture)
            .map(|l| (l.id, l.sync))
            .collect();
        let mut all = EventReply::NONE;
        for (id, sync) in told {
            self.run(|| LAST_REPLY.set(EventReply::NONE));
            self.state.borrow_mut().post(id, data.clone());
            self.settle().await;
            if sync {
                let reply = self.run(|| LAST_REPLY.get());
                all.prevent_default |= reply.prevent_default;
                all.stop_propagation |= reply.stop_propagation;
            }
        }
        all
    }

    /// `target.dispatchEvent(new Event(event, { bubbles: true, ..fields }))`; then settle.
    pub async fn dispatch(&mut self, target: &El, event: &str, fields: Value) -> Dispatched {
        let mut data = fields;
        data["type"] = json!(event);
        let node = target.node_ref().expect("an element with a ref");
        let host = self.host();
        let mut path = Vec::new();
        assert!(host.path_to(node, &mut path), "the element is gone");
        let refs: Vec<&str> = path.iter().filter_map(|el| el.node_ref()).collect();

        let mut result = Dispatched::default();
        let phases = refs
            .iter()
            .map(|node| (*node, true))
            .chain(refs.iter().rev().map(|node| (*node, false)));
        for (node, capture) in phases {
            let reply = self.tell(Some(node), capture, event, &data).await;
            result.default_prevented |= reply.prevent_default;
            if reply.stop_propagation {
                return result;
            }
        }
        result.reached_host = true;
        self.component_handlers(target, event, &data);
        self.settle().await;
        self.tell(None, false, event, &data).await;
        result
    }

    /// An event on `window` itself; then settle.
    pub async fn dispatch_window(&mut self, event: &str, fields: Value) {
        let mut data = fields;
        data["type"] = json!(event);
        self.tell(None, false, event, &data).await;
        self.settle().await;
    }

    /// The rsx handlers of `target` and its ancestors.
    fn component_handlers(&self, target: &El, event: &str, data: &Value) {
        let platform = if event == "click" {
            PlatformEventData::new(Box::new(SerializedMouseData::default()))
        } else if event.starts_with("pointer") {
            let number = |name: &str| data[name].as_f64().unwrap_or(0.0);
            let pointer: SerializedPointerData = serde_json::from_value(json!({
                "alt_key": false, "ctrl_key": false, "meta_key": false, "shift_key": false,
                "button": number("button") as i64, "buttons": number("buttons") as i64,
                "client_x": number("clientX"), "client_y": number("clientY"),
                "offset_x": 0.0, "offset_y": 0.0, "page_x": 0.0, "page_y": 0.0,
                "screen_x": 0.0, "screen_y": 0.0,
                "pointer_id": number("pointerId") as i64, "pointer_type": data["pointerType"],
                "width": 1.0, "height": 1.0, "pressure": 0.0, "tangential_pressure": 0.0,
                "tilt_x": 0, "tilt_y": 0, "twist": 0, "is_primary": true,
            }))
            .expect("a pointer event");
            PlatformEventData::new(Box::new(pointer))
        } else {
            return;
        };
        let id = target.id.expect("the element has something dynamic on it");
        let data: Rc<dyn Any> = Rc::new(platform);
        self.dom
            .runtime()
            .handle_event(event, Event::new(data, true), id);
    }

    // ---- reading the tree ----

    fn render_tree(&self) -> El {
        let mut children = Vec::new();
        self.walk(self.dom.base_scope().root_node(), &mut children);
        El {
            tag: "div".to_string(),
            children,
            ..Default::default()
        }
    }

    fn walk(&self, vnode: &VNode, out: &mut Vec<Node>) {
        for (index, root) in vnode.template.roots.iter().enumerate() {
            let id = vnode.mounted_root(index, &self.dom);
            self.walk_template(vnode, root, id, out);
        }
    }

    fn walk_template(
        &self,
        vnode: &VNode,
        node: &TemplateNode,
        root_id: Option<ElementId>,
        out: &mut Vec<Node>,
    ) {
        match node {
            TemplateNode::Element {
                tag,
                attrs,
                children,
                ..
            } => {
                let mut el = El {
                    tag: tag.to_string(),
                    id: root_id,
                    ..Default::default()
                };
                for attr in attrs.iter() {
                    match attr {
                        TemplateAttribute::Static { name, value, .. } => {
                            el.attrs.push((name.to_string(), value.to_string()));
                        }
                        TemplateAttribute::Dynamic { id } => {
                            el.id = vnode.mounted_dynamic_attribute(*id, &self.dom).or(el.id);
                            for attr in vnode.dynamic_attrs[*id].iter() {
                                if let Some(value) = attr_text(&attr.value) {
                                    el.attrs.push((attr.name.to_string(), value));
                                }
                            }
                        }
                    }
                }
                for child in children.iter() {
                    self.walk_template(vnode, child, None, &mut el.children);
                }
                out.push(Node::El(el));
            }
            TemplateNode::Text { text } => out.push(Node::Text(text.to_string())),
            TemplateNode::Dynamic { id } => match &vnode.dynamic_nodes[*id] {
                DynamicNode::Component(component) => {
                    if let Some(scope) = component.mounted_scope(*id, vnode, &self.dom) {
                        self.walk(scope.root_node(), out);
                    }
                }
                DynamicNode::Text(text) => out.push(Node::Text(text.value.clone())),
                DynamicNode::Fragment(nodes) => {
                    for node in nodes {
                        self.walk(node, out);
                    }
                }
                DynamicNode::Placeholder(_) => {}
            },
        }
    }
}

fn attr_text(value: &AttributeValue) -> Option<String> {
    match value {
        AttributeValue::Text(text) => Some(text.clone()),
        AttributeValue::Float(number) => Some(number.to_string()),
        AttributeValue::Int(number) => Some(number.to_string()),
        AttributeValue::Bool(on) => on.then(|| "true".to_string()),
        AttributeValue::Listener(_) | AttributeValue::Any(_) | AttributeValue::None => None,
    }
}

/// A count a test's handlers write (`vi.fn()`), per window.
pub type Calls<T> = crate::window_local::WindowLocal<RefCell<Vec<T>>>;

/// A number a test changes while the window is open (the fake layout's), per test.
#[derive(Clone, Default)]
pub struct Px(Rc<Cell<f64>>);

impl Px {
    pub fn new(value: f64) -> Self {
        Self(Rc::new(Cell::new(value)))
    }
    pub fn set(&self, value: f64) {
        self.0.set(value);
    }
    pub fn get(&self) -> f64 {
        self.0.get()
    }
}
