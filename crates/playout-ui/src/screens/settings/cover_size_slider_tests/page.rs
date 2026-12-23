//! The page the cover-size slider's tests run in: what jsdom was for CoverSizeSlider.test.tsx.
//!
//! A headless window renders the component; this module plays the page behind `crate::dom` for it (a Dioxus
//! `Document`): it finds elements in the rendered tree, answers measurements and sends events to the listeners and the
//! component handlers. As in jsdom nothing is laid out (every box is 0 by 0), except the slider's rail, which the test
//! put 400px wide at x=100; and custom properties do not resolve.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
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
    set_event_converter, PlatformEventData, SerializedHtmlEventConverter, SerializedImageData,
    SerializedMouseData, SerializedPointerData,
};
use dioxus::prelude::*;
use serde_json::{json, Value};
use tokio::time::Instant;

use super::super::cover_size_slider::LAST_REPLY;
use crate::dom::EventReply;

// ---- the rendered tree -------------------------------------------------------------------------------------------

/// One rendered element.
#[derive(Debug, Clone, Default)]
pub struct El {
    pub tag: String,
    /// Attributes, as rendered; absent when false or not set.
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
    id: Option<ElementId>,
}

#[derive(Debug, Clone)]
enum Node {
    El(El),
    Text(String),
}

impl El {
    /// `getAttribute(name)`.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// `classList.contains(class)`.
    pub fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|classes| classes.split_whitespace().any(|c| c == class))
    }

    /// `style.getPropertyValue(name)`: of the `style` text, or a style attribute of its own.
    pub fn style(&self, name: &str) -> Option<&str> {
        let text = self.attr("style").unwrap_or_default();
        text.split(';')
            .filter_map(|rule| rule.split_once(':'))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
            .or_else(|| self.attr(name))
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

    fn elements(&self) -> impl Iterator<Item = &El> {
        self.children.iter().filter_map(|child| match child {
            Node::El(el) => Some(el),
            Node::Text(_) => None,
        })
    }

    /// `querySelectorAll` for a list of `tag`, `.class`, `[attr]` and `[attr="value"]`.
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
            let Some(inner) = one
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            else {
                return self.tag == one;
            };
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

struct Listener {
    id: u64,
    /// The element's `data-ref`; `None` is `window`.
    node: Option<String>,
    event: String,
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
    /// `window.innerWidth`, `window.innerHeight`.
    window: Cell<(f64, f64)>,
}

/// `window` as crate::dom reaches it.
struct FakePage {
    state: Rc<RefCell<State>>,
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
    /// `po.node(target)` for an element, and the steps `parentElement` and `closest(selector)` from it.
    fn resolve(&self, target: &Value) -> Option<El> {
        let mut path = Vec::new();
        self.tree
            .path_to(target["b"]["r"].as_str()?, &mut path)
            .then_some(())?;
        for step in target["p"].as_array().into_iter().flatten() {
            match step[0].as_str() {
                Some("p") => {
                    path.pop();
                }
                Some("c") => {
                    let selector = step[1].as_str()?;
                    while !path.last()?.matches(selector) {
                        path.pop();
                    }
                }
                _ => panic!("a step this page does not know: {step}"),
            }
        }
        path.last().map(|el| (*el).clone())
    }

    fn post(&mut self, id: u64, data: Value) {
        self.messages.push_back(json!([id, data]));
        if let Some(waker) = self.channel.take() {
            waker.wake();
        }
    }

    /// One call of `po.run`.
    fn op(&self, call: &Value) -> Value {
        let Some(el) = self.resolve(&call[0]) else {
            return Value::Null;
        };
        // A 400px rail from x=100: step i (of 7) sits at 100 + i * 66.7.
        let rect = if el.has_class("cover-size__rail") {
            json!({
                "x": 100, "y": 0, "width": 400, "height": 20,
                "left": 100, "right": 500, "top": 0, "bottom": 20,
            })
        } else {
            json!({})
        };
        match call[1].as_str().unwrap_or_default() {
            "exists" => json!(true),
            "rect" => rect,
            "metrics" => json!({ "rect": rect }),
            // The rest (scrolling, pointer capture, the focus engine's marks) shows nowhere here.
            _ => Value::Null,
        }
    }

    fn run_script(&mut self, script: &str) -> Value {
        if let Some(calls) = arguments(script, "return window.__po.run(") {
            let calls = calls[0].as_array().cloned().unwrap_or_default();
            return calls.iter().map(|call| self.op(call)).collect();
        }
        if let Some(args) = arguments(script, "window.__po.listen(") {
            let node = args[1]["b"]["r"].as_str().map(str::to_string);
            // As the page: nothing to listen on when the element is not there.
            if (node.is_none() && args[1]["b"] != "w")
                || (node.is_some() && self.resolve(&args[1]).is_none())
            {
                return Value::Null;
            }
            self.listeners.push(Listener {
                id: args[0].as_u64().expect("a listener's id"),
                node,
                event: args[2].as_str().unwrap_or_default().to_string(),
                sync: args[3]["sync"] == true,
            });
            return Value::Null;
        }
        if let Some(args) = arguments(script, "window.__po.stop(") {
            self.listeners
                .retain(|listener| args[0].as_u64() != Some(listener.id));
            return Value::Null;
        }
        // requestAnimationFrame: the frame is painted now.
        if let Some(rest) = script.strip_prefix("window.__po.frames(") {
            let (id, options) = rest.split_once(',').expect("the options of a frame");
            assert!(options.contains("once: true"), "a frame loop: {script}");
            self.post(id.parse().expect("a frame's id"), json!({ "now": 0 }));
            return Value::Null;
        }
        if script.contains("window.matchMedia(") {
            return json!(false);
        }
        // The probe of cover_size.rs: jsdom resolves neither var() nor calc().
        if script.contains("--library-grid-inset-x") {
            let (width, height) = self.window.get();
            return json!({
                "windowWidth": width,
                "windowHeight": height,
                "probeWidth": null,
                "probeHeight": null,
                "probeMarginLeft": null,
            });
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

/// A window with one component in it.
pub struct Page {
    dom: VirtualDom,
    state: Rc<RefCell<State>>,
}

impl Page {
    /// The window (`width` by `height`), with nothing rendered yet: set it up with [`Page::run`], then
    /// [`Page::render`].
    pub fn new(root: fn() -> Element, width: f64, height: f64) -> Self {
        let state = Rc::new(RefCell::new(State {
            window: Cell::new((width, height)),
            ..Default::default()
        }));
        let dom = VirtualDom::new(root);
        let page: Rc<dyn Document> = Rc::new(FakePage {
            state: state.clone(),
            owner: Default::default(),
        });
        dom.provide_root_context(page);
        Self { dom, state }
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

    /// `window.innerWidth = width; window.innerHeight = height`, and the `resize` it means.
    pub async fn resize(&mut self, width: f64, height: f64) {
        self.state.borrow().window.set((width, height));
        self.tell(None, "resize", json!({ "type": "resize" })).await;
    }

    /// One turn of the window: what is due by `until` runs, then a render and the page's answers. Whether anything
    /// happened.
    async fn turn(&mut self, until: Instant) -> bool {
        let worked = tokio::time::timeout_at(until, self.dom.wait_for_work())
            .await
            .is_ok();
        self.dom.render_immediate(&mut NoOpMutations);
        self.answer() || worked
    }

    /// Let effects, tasks, renders and the page's answers come through until nothing is due. The clock moves by a few
    /// milliseconds only.
    pub async fn settle(&mut self) {
        let mut quiet = 0;
        for _ in 0..500 {
            let worked = self.turn(Instant::now() + Duration::from_millis(1)).await;
            quiet = if worked { 0 } else { quiet + 1 };
            if quiet == 3 {
                return;
            }
        }
        panic!("the window never comes to rest");
    }

    /// `act(() => vi.advanceTimersByTime(ms))`.
    pub async fn advance(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            self.turn(until).await;
        }
        self.settle().await;
    }

    /// Run the scripts that wait, on the tree as it is rendered now.
    fn answer(&mut self) -> bool {
        let tree = self.host();
        self.state.borrow_mut().tree = tree;
        let mut answered = false;
        loop {
            let Some((script, answer)) = self.state.borrow_mut().jobs.pop_front() else {
                return answered;
            };
            answered = true;
            let value = self.state.borrow_mut().run_script(&script);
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

    /// The rendered tree, under an element that stands for the host `<div>`.
    pub fn host(&self) -> El {
        let mut children = Vec::new();
        self.walk(self.dom.base_scope().root_node(), &mut children);
        El {
            tag: "div".to_string(),
            children,
            ..Default::default()
        }
    }

    /// `querySelector`, which finds one.
    pub fn find(&self, selector: &str) -> El {
        self.query(selector)
            .unwrap_or_else(|| panic!("no {selector} on the page"))
    }

    /// `querySelector`.
    pub fn query(&self, selector: &str) -> Option<El> {
        self.host().first(selector).cloned()
    }

    // ---- events ----

    /// Send an event to the listeners of `node` (`None`: `window`); then settle. Whether one of them prevented the
    /// default.
    async fn tell(&mut self, node: Option<&str>, event: &str, data: Value) -> bool {
        let told: Vec<(u64, bool)> = self
            .state
            .borrow()
            .listeners
            .iter()
            .filter(|l| l.node.as_deref() == node && l.event == event)
            .map(|l| (l.id, l.sync))
            .collect();
        let mut prevented = false;
        for (id, sync) in told {
            self.run(|| LAST_REPLY.set(EventReply::NONE));
            self.state.borrow_mut().post(id, data.clone());
            self.settle().await;
            prevented |= sync && self.run(|| LAST_REPLY.get()).prevent_default;
        }
        self.settle().await;
        prevented
    }

    /// `target.dispatchEvent(new WheelEvent('wheel', { deltaY }))`: its `defaultPrevented`.
    pub async fn wheel(&mut self, target: &El, delta_y: f64) -> bool {
        let node = target.node_ref().expect("an element with a ref");
        let data = json!({ "type": "wheel", "deltaX": 0, "deltaY": delta_y });
        self.tell(Some(node), "wheel", data).await
    }

    /// `target.dispatchEvent(new MouseEvent('click', { bubbles: true }))`; then settle.
    pub async fn click(&mut self, target: &El) {
        self.dispatch(
            target,
            "click",
            Box::new(SerializedMouseData::default()),
            true,
        )
        .await;
    }

    /// `target.dispatchEvent(new Event('error'))` on an image; then settle.
    pub async fn image_error(&mut self, target: &El) {
        let data: SerializedImageData =
            serde_json::from_value(json!({ "load_error": true })).expect("an image event");
        self.dispatch(target, "error", Box::new(data), false).await;
    }

    /// A pointer event of the left mouse button at `client_x`, bubbling; then settle.
    pub async fn pointer(&mut self, event: &str, target: &El, client_x: f64) {
        let data: SerializedPointerData = serde_json::from_value(json!({
            "alt_key": false, "ctrl_key": false, "meta_key": false, "shift_key": false,
            "button": 0, "buttons": 1,
            "client_x": client_x, "client_y": 0.0,
            "offset_x": 0.0, "offset_y": 0.0, "page_x": 0.0, "page_y": 0.0,
            "screen_x": 0.0, "screen_y": 0.0,
            "pointer_id": 1, "pointer_type": "mouse",
            "width": 1.0, "height": 1.0, "pressure": 0.0, "tangential_pressure": 0.0,
            "tilt_x": 0, "tilt_y": 0, "twist": 0, "is_primary": true,
        }))
        .expect("a pointer event");
        self.dispatch(target, event, Box::new(data), true).await;
    }

    /// The rsx handlers of `target` (and of its ancestors when it bubbles); then settle.
    async fn dispatch(&mut self, target: &El, event: &str, data: Box<dyn Any>, bubbles: bool) {
        let id = target.id.expect("the element has something dynamic on it");
        let data: Rc<dyn Any> = Rc::new(PlatformEventData::new(data));
        self.dom
            .runtime()
            .handle_event(event, Event::new(data, bubbles), id);
        self.settle().await;
    }

    // ---- reading the tree ----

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
