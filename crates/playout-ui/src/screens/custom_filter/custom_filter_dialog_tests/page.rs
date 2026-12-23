//! What `createRoot(host).render(..)` with jsdom was for the dialog's tests: a component mounted in a headless window,
//! its rendered tree read as plain elements, clicks and typed text sent to them.
//!
//! The same idea as components/console_icon_tests/page.rs, which only clicks: this one also types into a field, sends
//! two clicks with nothing in between, and lets a chosen time pass. There is no layout and no `document`.

use std::any::Any;
use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use dioxus::core::{
    AttributeValue, DynamicNode, ElementId, NoOpMutations, ScopeId, TemplateAttribute,
    TemplateNode, VNode, VirtualDom,
};
use dioxus::html::{
    set_event_converter, PlatformEventData, SerializedFormData, SerializedHtmlEventConverter,
    SerializedMouseData,
};
use dioxus::prelude::*;

use crate::rt;

/// One wait of [`Page::run_for`].
const STEP_MS: u64 = 10;
/// How long [`Page::settle`] lets the window run: longer than the slow mock API takes to answer twice.
const SETTLE_MS: u64 = 2_000;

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
}

impl Page {
    /// The window, with nothing rendered yet: set it up with [`Page::run`], then [`Page::render`].
    pub fn new(root: impl Fn() -> Element + Clone + 'static) -> Self {
        Self {
            dom: VirtualDom::new_with_props(move |_: ()| root(), ()),
        }
    }

    /// `act(() => root.render(..))`.
    pub fn render(&mut self) {
        self.dom.rebuild_in_place();
    }

    /// Run `f` in the window (its stores, its API).
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        self.dom.in_scope(ScopeId::ROOT, f)
    }

    /// Await something in the window: its answer, once the window has settled.
    pub async fn ask<R: 'static>(&mut self, future: impl Future<Output = R> + 'static) -> R {
        let answer = Rc::new(RefCell::new(None));
        let slot = answer.clone();
        self.run(move || {
            rt::spawn_detached(async move {
                let value = future.await;
                *slot.borrow_mut() = Some(value);
            });
        });
        self.settle().await;
        let value = answer.borrow_mut().take();
        value.expect("the answer came while the window settled")
    }

    /// Let `ms` milliseconds pass at most, running the timers, tasks, effects and renders that are due.
    pub async fn run_for(&mut self, ms: u64) {
        for _ in 0..ms / STEP_MS {
            let _ = tokio::time::timeout(Duration::from_millis(STEP_MS), self.dom.wait_for_work())
                .await;
            self.dom.render_immediate(&mut NoOpMutations);
        }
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
