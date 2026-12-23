//! What `createRoot(host).render(..)` with jsdom was for the sheet's tests: a component mounted in a headless window,
//! its rendered tree read as plain elements, clicks, keys and typed text sent to them.
//!
//! The same idea as components/console_icon_tests/page.rs, which only clicks and is private to the components. There is
//! no layout and no `document`: what waits for a measurement or for `document.activeElement` never comes. A test that
//! needs those asks for [`Page::with_document`], which plays the page behind `crate::dom` (a Dioxus `Document`) as jsdom
//! did: every box is 0 by 0, the window 1024 by 768, and an element can have the DOM focus.

use std::any::Any;
use std::cell::RefCell;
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
use dioxus::html::input_data::keyboard_types::{Code, Key, Location, Modifiers};
use dioxus::html::{
    set_event_converter, PlatformEventData, SerializedFormData, SerializedHtmlEventConverter,
    SerializedKeyboardData, SerializedMouseData,
};
use dioxus::prelude::*;
use serde_json::{json, Value};

/// One wait of [`Page::run_for`].
const STEP_MS: u64 = 10;
/// How long [`Page::settle`] lets the window run: longer than the slow mock API takes to answer twice.
const SETTLE_MS: u64 = 2_000;
/// How many answers in a row the page gives within one step.
const ANSWERS_PER_STEP: usize = 20;

/// One rendered element.
#[derive(Debug, Clone, Default)]
pub struct El {
    pub tag: String,
    /// Attributes as rendered; absent when false or not set.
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
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// `classList.contains(name)`.
    pub fn has_class(&self, name: &str) -> bool {
        self.attr("class")
            .is_some_and(|class| class.split_whitespace().any(|part| part == name))
    }

    /// `querySelector('.<name>')`.
    pub fn class(&self, name: &str) -> Option<El> {
        self.first(|el| el.has_class(name))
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

    /// `querySelectorAll`, with a closure for the selector: the descendants in document order.
    pub fn all(&self, matches: &dyn Fn(&El) -> bool) -> Vec<El> {
        let mut found = Vec::new();
        for child in &self.children {
            if let Node::El(el) = child {
                if matches(el) {
                    found.push(el.clone());
                }
                found.extend(el.all(matches));
            }
        }
        found
    }

    /// `querySelector`.
    pub fn first(&self, matches: impl Fn(&El) -> bool) -> Option<El> {
        self.all(&matches).into_iter().next()
    }
}

#[derive(Default)]
struct Answer {
    value: Option<Value>,
    waker: Option<Waker>,
}

#[derive(Default)]
struct DocumentState {
    /// The scripts that wait for the page, oldest first.
    jobs: VecDeque<(String, Rc<RefCell<Answer>>)>,
    /// `document.activeElement`, by its `data-ref`; `None` is `<body>`.
    active: Option<String>,
}

/// `window` as `crate::dom` reaches it.
struct FakeDocument {
    state: Rc<RefCell<DocumentState>>,
    owner: dioxus::signals::Owner,
}

impl Document for FakeDocument {
    fn eval(&self, js: String) -> Eval {
        let evaluator: Box<dyn Evaluator> = if js.starts_with("window.__po.attach(") {
            Box::new(Channel)
        } else {
            let answer = Rc::new(RefCell::new(Answer::default()));
            self.state.borrow_mut().jobs.push_back((js, answer.clone()));
            Box::new(Job(answer))
        };
        Eval::new(self.owner.insert(evaluator))
    }
}

/// The page's side of the channel that carries events to `crate::dom`: it stays open and none comes.
struct Channel;

impl Evaluator for Channel {
    fn send(&self, _data: Value) -> Result<(), EvalError> {
        Err(EvalError::Unsupported)
    }
    fn poll_recv(&mut self, _: &mut Context<'_>) -> Poll<Result<Value, EvalError>> {
        Poll::Pending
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

impl DocumentState {
    /// `po.node(target)`: an element by its `data-ref` or the active one, then `querySelector(tag)` from it. Nothing in
    /// these tests takes another way to an element.
    fn resolve(&self, tree: &El, target: &Value) -> Option<El> {
        let node_ref = if target["b"] == "a" {
            self.active.as_deref()?
        } else {
            target["b"]["r"].as_str()?
        };
        let mut el = tree.first(|el| el.attr("data-ref") == Some(node_ref))?;
        for step in target["p"].as_array().into_iter().flatten() {
            if step[0] != "q" {
                return None;
            }
            let tag = step[1].as_str()?;
            el = el.first(|child| child.tag == tag)?;
        }
        Some(el)
    }

    /// One call of `po.run`.
    fn op(&mut self, tree: &El, call: &Value) -> Value {
        let Some(el) = self.resolve(tree, &call[0]) else {
            return Value::Null;
        };
        let node_ref = el.attr("data-ref");
        let is_active = node_ref.is_some() && node_ref == self.active.as_deref();
        match call[1].as_str().unwrap_or_default() {
            "exists" | "connected" => json!(true),
            // Nothing is laid out: all zeros.
            "rect" => json!({}),
            "isActive" => json!(is_active),
            "focus" => {
                self.active = node_ref.map(str::to_string);
                Value::Null
            }
            "blur" => {
                if is_active {
                    self.active = None;
                }
                Value::Null
            }
            // The rest (scrolling, the portal layer, the focus engine's marks) shows nowhere here.
            _ => Value::Null,
        }
    }

    fn run_script(&mut self, tree: &El, script: &str) -> Value {
        if script == "return window.__po.windowInfo();" {
            return json!({
                "innerWidth": 1024,
                "innerHeight": 768,
                "devicePixelRatio": 1,
                "hasFocus": true,
            });
        }
        let calls = script
            .strip_prefix("return window.__po.run(")
            .and_then(|rest| rest.strip_suffix(");"))
            .and_then(|calls| serde_json::from_str::<Vec<Value>>(calls).ok());
        match calls {
            Some(calls) => calls.iter().map(|call| self.op(tree, call)).collect(),
            None => Value::Null,
        }
    }
}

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
    document: Option<Rc<RefCell<DocumentState>>>,
}

impl Page {
    /// The window, with nothing rendered yet: set it up with [`Page::run`], then [`Page::render`].
    pub fn new(root: impl Fn() -> Element + Clone + 'static) -> Self {
        Self {
            dom: VirtualDom::new_with_props(move |_: ()| root(), ()),
            document: None,
        }
    }

    /// The same window with a page behind `crate::dom` (see the module documentation). Before anything runs in it.
    pub fn with_document(mut self) -> Self {
        let state = Rc::new(RefCell::new(DocumentState::default()));
        let document: Rc<dyn Document> = Rc::new(FakeDocument {
            state: state.clone(),
            owner: Default::default(),
        });
        self.dom.provide_root_context(document);
        self.document = Some(state);
        self
    }

    /// `act(() => root.render(..))`.
    pub fn render(&mut self) {
        self.dom.rebuild_in_place();
    }

    /// Run `f` in the window (its stores, its API).
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        self.dom.in_scope(ScopeId::ROOT, f)
    }

    /// Let `ms` milliseconds pass at most, running the timers, tasks, effects and renders that are due.
    pub async fn run_for(&mut self, ms: u64) {
        for _ in 0..ms / STEP_MS {
            self.turn(Duration::from_millis(STEP_MS)).await;
            // What waited for the page goes on within the step.
            for _ in 0..ANSWERS_PER_STEP {
                if !self.answer() {
                    break;
                }
                self.turn(Duration::ZERO).await;
            }
        }
    }

    /// Wait at most `wait` for something to do, then render.
    async fn turn(&mut self, wait: Duration) {
        let _ = tokio::time::timeout(wait, self.dom.wait_for_work()).await;
        self.dom.render_immediate(&mut NoOpMutations);
    }

    /// Run the scripts that wait for the page, on the tree as it is rendered now. Whether there were any.
    fn answer(&self) -> bool {
        let Some(state) = &self.document else {
            return false;
        };
        let jobs = std::mem::take(&mut state.borrow_mut().jobs);
        if jobs.is_empty() {
            return false;
        }
        let tree = self.host();
        for (script, answer) in jobs {
            let value = state.borrow_mut().run_script(&tree, &script);
            let waker = {
                let mut answer = answer.borrow_mut();
                answer.value = Some(value);
                answer.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
        true
    }

    /// `element.focus()`, in a window [`Page::with_document`].
    pub fn focus(&self, element: &El) {
        let state = self.document.as_ref().expect("a window with a document");
        let node_ref = element.attr("data-ref").expect("an element with a ref");
        state.borrow_mut().active = Some(node_ref.to_string());
    }

    /// Let the window run until nothing is due any more for a while.
    pub async fn settle(&mut self) {
        self.run_for(SETTLE_MS).await;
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

    /// `element.dispatchEvent(new MouseEvent('click', { bubbles: true }))`: nothing else runs meanwhile.
    pub fn send_click(&self, element: &El) {
        self.send(element, "click", SerializedMouseData::default());
    }

    /// A left click on `element`, which bubbles; then settle.
    pub async fn click(&mut self, element: Option<El>) {
        self.send_click(&element.expect("no such element"));
        self.settle().await;
    }

    /// The field's text becomes `text` and it says so (`input`); then settle.
    pub async fn input(&mut self, field: Option<El>, text: &str) {
        let field = field.expect("no such field");
        self.send(
            &field,
            "input",
            SerializedFormData::new(text.to_string(), Vec::new()),
        );
        self.settle().await;
    }

    /// `element.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }))`; then settle.
    pub async fn key(&mut self, element: Option<El>, key: Key, code: Code) {
        self.send(
            &element.expect("no such element"),
            "keydown",
            SerializedKeyboardData::new(
                key,
                code,
                Location::Standard,
                false,
                Modifiers::empty(),
                false,
            ),
        );
        self.settle().await;
    }

    fn send<D: 'static>(&self, element: &El, event: &str, data: D) {
        let id = element.id.expect("the element has something dynamic on it");
        let data: Rc<dyn Any> = Rc::new(PlatformEventData::new(Box::new(data)));
        self.dom
            .runtime()
            .handle_event(event, Event::new(data, true), id);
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
