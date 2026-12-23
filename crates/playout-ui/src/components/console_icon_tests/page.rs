//! What `createRoot(host).render(..)` with jsdom was for this batch's component tests: a component mounted in a
//! headless window, its rendered tree read as plain elements, and clicks sent to them.
//!
//! `testing::ui_test` runs a body *inside* its window; these tests look at the window from outside, because the
//! rendered nodes are only readable through the `VirtualDom` itself. The clock is paused in the same way. There is
//! no layout and no `document`: a query sees what this window's components rendered, nothing else.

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
    set_event_converter, PlatformEventData, SerializedHtmlEventConverter, SerializedMouseData,
};
use dioxus::prelude::*;

use crate::rt;

/// One rendered element.
#[derive(Debug, Clone, Default)]
pub struct El {
    pub tag: String,
    /// Attributes and inline styles (`style:<property>`), as rendered; absent when false or not set.
    pub attrs: Vec<(String, String)>,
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

    /// `querySelector('.class')`.
    pub fn class(&self, class: &str) -> Option<El> {
        self.first(|el| el.has_class(class))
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
    /// The window, with nothing rendered yet: set the stores with [`Page::run`], then [`Page::render`].
    pub fn new(root: impl Fn() -> Element + Clone + 'static) -> Self {
        Self {
            dom: VirtualDom::new_with_props(move |_: ()| root(), ()),
        }
    }

    /// Mounted at once.
    pub fn mount(root: impl Fn() -> Element + Clone + 'static) -> Self {
        let mut page = Self::new(root);
        page.render();
        page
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

    /// Let timers, tasks, effects and renders run until nothing is due any more for a while.
    pub async fn settle(&mut self) {
        for _ in 0..200 {
            let _ = tokio::time::timeout(Duration::from_millis(10), self.dom.wait_for_work()).await;
            self.dom.render_immediate(&mut NoOpMutations);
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

    /// A left click on `element`, which bubbles; then settle.
    pub async fn click(&mut self, element: Option<El>) {
        let id = element
            .expect("no such element")
            .id
            .expect("the clicked element has something dynamic on it");
        let data: Rc<dyn Any> = Rc::new(PlatformEventData::new(Box::new(
            SerializedMouseData::default(),
        )));
        self.dom
            .runtime()
            .handle_event("click", Event::new(data, true), id);
        self.settle().await;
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
                        TemplateAttribute::Static {
                            name,
                            value,
                            namespace,
                        } => push_attr(&mut el, name, *namespace, value.to_string()),
                        TemplateAttribute::Dynamic { id } => {
                            el.id = vnode.mounted_dynamic_attribute(*id, &self.dom).or(el.id);
                            for attr in vnode.dynamic_attrs[*id].iter() {
                                if let Some(value) = attr_text(&attr.value) {
                                    push_attr(&mut el, attr.name, attr.namespace, value);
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

fn push_attr(el: &mut El, name: &str, namespace: Option<&str>, value: String) {
    let name = if namespace == Some("style") {
        format!("style:{name}")
    } else {
        name.to_string()
    };
    el.attrs.push((name, value));
}
