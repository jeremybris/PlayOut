//! Equal candidates go to the first in the document, whatever order the components rendered in (see
//! `SpatialNavigationService::next_order`).
//!
//! The window here has a page of a kind: after every render the rendered tree is read, as a WebView would have it, and
//! the layout adapter answers the document order from that.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;

use dioxus::core::{
    AttributeValue, DynamicNode, NoOpMutations, ScopeId, TemplateAttribute, TemplateNode, VNode,
    VirtualDom,
};
use dioxus::prelude::*;
use futures::future::LocalBoxFuture;

use crate::dom::NodeRef;
use crate::react::use_mount;
use crate::testing::settle;
use crate::window_local::WindowLocal;

use super::service::service;
use super::*;

/// The elements with a `data-ref`, in the order they end.
static DOCUMENT: WindowLocal<RefCell<Vec<NodeRef>>> = WindowLocal::new(|| RefCell::new(Vec::new()));
/// `[left, top, width, height]` by focus key; everything else is empty, so all of it is equally near.
static RECTS: WindowLocal<RefCell<HashMap<&'static str, [f64; 4]>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));
/// The focus keys in the order their components rendered first.
static RENDERED: WindowLocal<RefCell<Vec<String>>> = WindowLocal::new(|| RefCell::new(Vec::new()));
/// What the root of a test shows.
static SHOWN: WindowLocal<Cell<Option<Signal<Vec<&'static str>>>>> =
    WindowLocal::new(|| Cell::new(None));

struct TreePage;

impl LayoutAdapter for TreePage {
    fn add_event_listeners(&self, _listeners: KeyEventListeners, _options: AdapterOptions) {}

    fn remove_event_listeners(&self) {}

    fn measure_layouts(
        &self,
        targets: Vec<MeasureTarget>,
    ) -> LocalBoxFuture<'static, MeasuredLayouts> {
        let layouts = targets
            .iter()
            .map(|target| {
                let rect = RECTS.with_ref(|rects| rects.get(target.focus_key.as_str()).copied());
                let [left, top, width, height] = rect.unwrap_or_default();
                FocusableComponentLayout {
                    node: target.node,
                    ..FocusableComponentLayout::from_rect(left, top, width, height)
                }
            })
            .collect();
        Box::pin(async move {
            tokio::task::yield_now().await;
            MeasuredLayouts {
                layouts,
                window_inner_width: None,
            }
        })
    }

    fn document_order(
        &self,
        nodes: Vec<Option<NodeRef>>,
    ) -> LocalBoxFuture<'static, Vec<Option<u64>>> {
        let places: Vec<Option<u64>> = DOCUMENT.with_ref(|document| {
            nodes
                .iter()
                .map(|node| {
                    let place = document.iter().position(|other| Some(*other) == *node)?;
                    Some(place as u64)
                })
                .collect()
        });
        Box::pin(async move {
            tokio::task::yield_now().await;
            places
        })
    }

    fn blur_node(&self, _node: Option<NodeRef>, _options: AdapterOptions) {}

    fn focus_node(&self, _node: Option<NodeRef>, _options: AdapterOptions) {}
}

fn walk(dom: &VirtualDom, vnode: &VNode, out: &mut Vec<NodeRef>) {
    for root in vnode.template.roots.iter() {
        walk_template(dom, vnode, root, out);
    }
}

fn walk_template(dom: &VirtualDom, vnode: &VNode, node: &TemplateNode, out: &mut Vec<NodeRef>) {
    match node {
        TemplateNode::Element {
            attrs, children, ..
        } => {
            for child in children.iter() {
                walk_template(dom, vnode, child, out);
            }
            for attr in attrs.iter() {
                let TemplateAttribute::Dynamic { id } = attr else {
                    continue;
                };
                for attr in vnode.dynamic_attrs[*id].iter() {
                    if let ("data-ref", AttributeValue::Text(value)) = (attr.name, &attr.value) {
                        out.extend(NodeRef::from_attr(value));
                    }
                }
            }
        }
        TemplateNode::Text { .. } => {}
        TemplateNode::Dynamic { id } => match &vnode.dynamic_nodes[*id] {
            DynamicNode::Component(component) => {
                if let Some(scope) = component.mounted_scope(*id, vnode, dom) {
                    walk(dom, scope.root_node(), out);
                }
            }
            DynamicNode::Fragment(nodes) => {
                for node in nodes {
                    walk(dom, node, out);
                }
            }
            DynamicNode::Text(_) | DynamicNode::Placeholder(_) => {}
        },
    }
}

/// The page has applied the render.
fn publish(dom: &VirtualDom) {
    let mut nodes = Vec::new();
    walk(dom, dom.base_scope().root_node(), &mut nodes);
    dom.in_scope(ScopeId::ROOT, || DOCUMENT.set(nodes));
}

/// `testing::ui_test_with_root`, with the page above.
fn page_test(root: fn() -> Element, body: impl Future<Output = ()> + 'static) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a tokio runtime for the test");
    runtime.block_on(async move {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        publish(&dom);
        let done = Rc::new(Cell::new(false));
        {
            let done = done.clone();
            dom.in_scope(ScopeId::ROOT, || {
                dioxus::core::spawn(async move {
                    body.await;
                    done.set(true);
                    // `wait_for_work` only returns for a render that is due.
                    dioxus::core::needs_update_any(ScopeId::ROOT);
                })
            });
        }
        while !done.get() {
            dom.wait_for_work().await;
            dom.render_immediate(&mut NoOpMutations);
            publish(&dom);
        }
        drop(dom);
    });
}

async fn quiet() {
    for _ in 0..3 {
        settle().await;
        idle().await;
    }
    settle().await;
}

fn rendered() -> Vec<String> {
    RENDERED.take()
}

fn focused() -> String {
    get_current_focus_key().unwrap_or_default()
}

fn show(keys: &[&'static str]) {
    let mut shown = SHOWN.get().expect("the root rendered");
    shown.set(keys.to_vec());
}

/// Ask for the first child of the screen again.
async fn focus_first() -> String {
    clear_last_focused_child("screen");
    set_focus("screen");
    quiet().await;
    focused()
}

/// The engine with the page above, and a screen that takes the focus when it mounts.
fn use_screen(shown: &[&'static str]) -> (UseFocusableResult, Signal<Vec<&'static str>>) {
    use_hook(|| {
        init_with(
            InitConfig::default(),
            InitExtras {
                layout_adapter: Some(Rc::new(TreePage) as Rc<dyn LayoutAdapter>),
                ..InitExtras::default()
            },
        );
    });
    let shown = use_signal(|| shown.to_vec());
    use_hook(|| SHOWN.set(Some(shown)));
    let screen = use_focusable(UseFocusableConfig {
        focus_key: Some("screen".to_string()),
        ..Default::default()
    });
    use_mount(|| set_focus("screen"));
    (screen, shown)
}

#[component]
fn Item(name: String, force_focus: Option<bool>) -> Element {
    use_hook(|| RENDERED.with_mut(|rendered| rendered.push(name.clone())));
    let item = use_focusable(UseFocusableConfig {
        focus_key: Some(name),
        force_focus,
        ..Default::default()
    });
    rsx! {
        div { "data-ref": "{item.node}" }
    }
}

/// Several focusables directly inside one element, some of them shown later.
fn siblings_root() -> Element {
    let (screen, shown) = use_screen(&[]);
    let shown = shown.read();
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            div { "data-ref": "{screen.node}",
                if shown.contains(&"start") {
                    Item { name: "start" }
                }
                Item { name: "a" }
                Item { name: "b" }
                if shown.contains(&"middle") {
                    Item { name: "middle" }
                }
                Item { name: "c" }
                if shown.contains(&"end") {
                    Item { name: "end" }
                }
            }
        }
    }
}

#[test]
fn a_screen_starts_on_the_first_of_several_siblings_in_one_element() {
    page_test(siblings_root, async {
        quiet().await;
        // What makes this a question at all: Dioxus renders them last to first.
        assert_eq!(rendered(), ["c", "b", "a"]);
        assert_eq!(focused(), "a");
        assert_eq!(service().focus_keys(), ["a", "b", "c", "screen"]);
    });
}

#[test]
fn a_sibling_that_is_inserted_later_takes_its_place_in_the_document() {
    page_test(siblings_root, async {
        quiet().await;
        assert_eq!(focused(), "a");

        show(&["middle", "end"]);
        quiet().await;
        assert_eq!(
            service().focus_keys(),
            ["a", "b", "middle", "c", "end", "screen"]
        );
        assert_eq!(focused(), "a", "an insertion moves no focus");
        assert_eq!(focus_first().await, "a");

        show(&["start", "end"]);
        quiet().await;
        assert_eq!(
            service().focus_keys(),
            ["start", "a", "b", "c", "end", "screen"]
        );
        assert_eq!(focus_first().await, "start");

        show(&["middle"]);
        quiet().await;
        assert_eq!(service().focus_keys(), ["a", "b", "middle", "c", "screen"]);
        assert_eq!(focus_first().await, "a");
    });
}

/// A full-width control between two rows of two half-width ones: Up and Down from it are ties.
fn halves_root() -> Element {
    let (screen, shown) = use_screen(&["wide"]);
    let shown = shown.read();
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            div { "data-ref": "{screen.node}",
                div {
                    if shown.contains(&"up-left") {
                        Item { name: "up-left" }
                    }
                    Item { name: "up-right" }
                }
                Item { name: "wide" }
                div {
                    if shown.contains(&"down-left") {
                        Item { name: "down-left" }
                    }
                    Item { name: "down-right" }
                }
            }
        }
    }
}

#[test]
fn an_arrow_goes_to_the_first_of_two_equally_near_siblings() {
    page_test(halves_root, async {
        RECTS.with_mut(|rects| {
            rects.insert("up-left", [0.0, 0.0, 95.0, 50.0]);
            rects.insert("up-right", [105.0, 0.0, 95.0, 50.0]);
            rects.insert("wide", [0.0, 60.0, 200.0, 50.0]);
            rects.insert("down-left", [0.0, 120.0, 95.0, 50.0]);
            rects.insert("down-right", [105.0, 120.0, 95.0, 50.0]);
        });
        quiet().await;
        assert_eq!(rendered(), ["down-right", "wide", "up-right"]);

        let go = |direction: Direction| async move {
            set_focus("wide");
            quiet().await;
            navigate_by_direction(direction, FocusDetails::default());
            quiet().await;
            focused()
        };
        assert_eq!(go(Direction::Down).await, "down-right");
        assert_eq!(go(Direction::Up).await, "up-right");

        // The left halves come later, each before the right one that was there first.
        show(&["up-left", "down-left"]);
        quiet().await;
        assert_eq!(go(Direction::Down).await, "down-left");
        assert_eq!(go(Direction::Up).await, "up-left");
    });
}

fn list_root() -> Element {
    let (screen, shown) = use_screen(&["x", "y"]);
    let names = shown.read().clone();
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            div { "data-ref": "{screen.node}",
                for name in names {
                    Item { key: "{name}", name: "{name}" }
                }
            }
        }
    }
}

#[test]
fn a_list_that_is_reordered_is_considered_in_its_new_order() {
    page_test(list_root, async {
        quiet().await;
        assert_eq!(focused(), "x");
        assert_eq!(service().focus_keys(), ["x", "y", "screen"]);

        show(&["w", "y", "x"]);
        quiet().await;
        assert_eq!(service().focus_keys(), ["w", "y", "x", "screen"]);
        assert_eq!(focus_first().await, "w");

        // Only moved, nothing registers: the choice itself asks for the order.
        show(&["y", "x", "w"]);
        quiet().await;
        assert_eq!(focus_first().await, "y");
        assert_eq!(service().focus_keys(), ["y", "x", "w", "screen"]);
    });
}

/// A focusable card with a focusable button inside, both children of the screen as far as the focus goes.
#[component]
fn Card() -> Element {
    let card = use_focusable(UseFocusableConfig {
        focus_key: Some("card".to_string()),
        ..Default::default()
    });
    rsx! {
        div { "data-ref": "{card.node}",
            Item { name: "inside" }
        }
    }
}

fn nested_root() -> Element {
    let (screen, _) = use_screen(&[]);
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            div { "data-ref": "{screen.node}",
                Card {}
                Item { name: "after" }
            }
        }
    }
}

#[test]
fn what_an_element_holds_comes_before_the_element_itself() {
    // React ran the mount effects of the children first.
    page_test(nested_root, async {
        quiet().await;
        assert_eq!(
            service().focus_keys(),
            ["inside", "card", "after", "screen"]
        );
        assert_eq!(focused(), "inside");
    });
}

/// Registered, but with no element in the page.
#[component]
fn Ghost() -> Element {
    use_focusable(UseFocusableConfig {
        focus_key: Some("ghost".to_string()),
        focusable: Some(false),
        ..Default::default()
    });
    rsx! {}
}

fn mixed_root() -> Element {
    let (screen, _) = use_screen(&[]);
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            div { "data-ref": "{screen.node}",
                Item { name: "a" }
                Item { name: "7" }
                Ghost {}
                Item { name: "b" }
                Item { name: "3" }
            }
        }
    }
}

#[test]
fn keys_like_array_indices_stay_first_and_an_unknown_place_stays_where_it_was() {
    page_test(mixed_root, async {
        quiet().await;
        assert_eq!(rendered(), ["3", "b", "7", "a"]);
        assert_eq!(
            service().focus_keys(),
            ["3", "7", "a", "b", "ghost", "screen"]
        );
        assert_eq!(focused(), "3");
    });
}

fn forced_root() -> Element {
    let _ = use_screen(&[]);
    // After the screen's own request, before anything has been measured.
    use_mount(|| set_focus(ROOT_FOCUS_KEY));
    rsx! {
        div {
            Item { name: "f1", force_focus: true }
            Item { name: "f2", force_focus: true }
        }
    }
}

#[test]
fn the_first_of_two_equal_force_focusable_components_is_forced() {
    page_test(forced_root, async {
        quiet().await;
        assert_eq!(rendered(), ["f2", "f1"]);
        assert_eq!(focused(), "f1");
    });
}
