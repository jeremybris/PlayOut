//! The rsx idioms UI_PORTING.md prescribes, compiled and rendered once, so the rule book cannot drift from what
//! Dioxus 0.7 accepts. Each test is the "after" of a rule; keep them in step with the document.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::core::{Mutation, VirtualDom};
use dioxus::prelude::*;

use crate::dom::{use_node_ref, NodeRef};
use crate::react::{use_effect_with, use_mount};
use crate::store::{create, StoreApi};

// ---- props: optional, children, callbacks ------------------------------------------------------------------------

#[derive(Props, Clone, PartialEq)]
struct BadgeProps {
    label: String,
    #[props(default)]
    tone: Option<String>,
    #[props(default = 1)]
    count: u32,
    #[props(default)]
    class: Option<String>,
    #[props(default)]
    on_press: Option<EventHandler<()>>,
    children: Element,
}

#[allow(non_snake_case)]
fn Badge(props: BadgeProps) -> Element {
    let class = crate::cx!(
        "badge",
        props.tone.as_ref().map(|tone| format!("badge--{tone}")),
        (props.count > 1).then_some("badge--many"),
        props.class
    );
    rsx! {
        span {
            class: "{class}",
            onclick: move |_| {
                if let Some(on_press) = props.on_press {
                    on_press.call(());
                }
            },
            "{props.label}"
            {props.children}
        }
    }
}

// ---- an icon held as a value (LucideIcon) ------------------------------------------------------------------------

#[derive(Props, Clone, PartialEq)]
struct GlyphProps {
    #[props(default = 24.0)]
    size: f64,
    #[props(default, into)]
    class: Option<String>,
}
type Glyph = fn(GlyphProps) -> Element;

#[allow(non_snake_case)]
fn Dot(props: GlyphProps) -> Element {
    rsx! { svg { width: "{props.size}", height: "{props.size}", class: props.class, circle { r: "2" } } }
}

// ---- a store ----------------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct CountState {
    count: u32,
}
static COUNT_STORE: StoreApi<CountState> = create(CountState::default);

thread_local! {
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}
fn log(line: impl Into<String>) {
    LOG.with(|l| l.borrow_mut().push(line.into()));
}

#[allow(non_snake_case)]
fn Screen() -> Element {
    let node: NodeRef = use_node_ref();
    let mut open = use_signal(|| true);
    let count = COUNT_STORE.use_select(|s| s.count);
    let items = vec![("a", "Alpha"), ("b", "Beta")];
    // `{...props}`: attributes and listeners made elsewhere, spread on the element.
    let spread: Vec<Attribute> = vec![
        Attribute::new("data-focused", "true", None, false),
        onpointerenter(move |_: PointerEvent| open.set(true)),
    ];
    let icon: Glyph = Dot;
    let Icon = icon;

    use_mount(|| {
        log("mount");
        || log("unmount")
    });
    use_effect_with(count, |count| {
        log(format!("count {count}"));
    });

    rsx! {
        div {
            "data-ref": "{node}",
            class: "screen",
            onclick: move |_| open.toggle(),
            ..spread,
            if open() {
                Badge { label: "one", tone: "accent".to_string(), on_press: move |_| COUNT_STORE.set_state(|s| s.count += 1),
                    em { "child" }
                }
            }
            for (id, label) in items {
                p { key: "{id}", "{label}" }
            }
            Icon { class: "glyph" }
        }
    }
}

#[test]
fn the_rule_books_rsx_renders() {
    LOG.with(|l| l.borrow_mut().clear());
    let mut dom = VirtualDom::new(Screen);
    let edits = dom.rebuild_to_vec().edits;
    let listeners: Vec<&str> = edits
        .iter()
        .filter_map(|edit| match edit {
            Mutation::NewEventListener { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert!(listeners.contains(&"click"), "{listeners:?}");
    assert!(listeners.contains(&"pointerenter"), "a spread listener is attached: {listeners:?}");
    let attributes: Vec<&str> = edits
        .iter()
        .filter_map(|edit| match edit {
            Mutation::SetAttribute { name, .. } => Some(*name),
            _ => None,
        })
        .collect();
    assert!(attributes.contains(&"data-ref"), "{attributes:?}");
    assert!(attributes.contains(&"data-focused"), "a spread attribute is set: {attributes:?}");
    // Effects run once the first render is in the page.
    dom.process_events();
    assert_eq!(LOG.with(|l| l.borrow().clone()), ["mount", "count 0"]);

    // A store change re-renders the component that selected it and re-runs the effect that depends on it.
    dom.in_runtime(|| COUNT_STORE.set_state(|s| s.count = 5));
    dom.render_immediate_to_vec();
    dom.process_events();
    assert_eq!(LOG.with(|l| l.borrow().clone()), ["mount", "count 0", "count 5"]);
    drop(dom);
    assert_eq!(LOG.with(|l| l.borrow().last().cloned()).as_deref(), Some("unmount"));
}

// ---- the remaining forms the rule book shows, compiled ------------------------------------------------------------

#[derive(Clone, PartialEq)]
struct TrackContext(Option<String>);

#[component]
fn Provider(track: String, children: Element) -> Element {
    let mut ctx = use_context_provider(|| Signal::new(TrackContext(None)));
    crate::react::set_if_changed(&mut ctx, TrackContext(Some(track.clone())));
    rsx! { {children} }
}

#[component]
fn Spinner(#[props(default = 24.0)] size: f64, #[props(default)] label: Option<String>) -> Element {
    let track = try_use_context::<Signal<TrackContext>>().and_then(|ctx| ctx.read().0.clone());
    rsx! {
        div { class: "spinner", width: "{size}px", aria_label: label, "data-track": track }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    A,
    B,
}

#[component]
fn Forms(error: Option<String>, tab: Tab, on_change: EventHandler<String>, can_drop: Callback<String, bool>) -> Element {
    let mut text = use_signal(String::new);
    let mut on = use_signal(|| false);
    let mut wheel = use_signal(|| 0.0);
    let on_key = use_callback(move |evt: KeyboardEvent| {
        if evt.key().to_string() == "Enter" && !evt.is_auto_repeating() && !evt.modifiers().ctrl() {
            evt.prevent_default();
            on_change.call(text());
        }
    });
    let badge = can_drop.call("x".to_string()).then(|| rsx! { b { "droppable" } });
    let mut rows: Vec<Element> = Vec::new();
    for (index, name) in ["one", "two"].iter().enumerate() {
        rows.push(rsx! { li { key: "{name}", "{index}: {name}" } });
    }
    let clip = crate::react::use_id();
    let p = 0.5;
    rsx! {
        if let Some(error) = error {
            p { class: "err", "{error}" }
        } else {
            Spinner { label: "busy" }
        }
        {match tab {
            Tab::A => rsx! { i { "a" } },
            Tab::B => rsx! { i { "b" } },
        }}
        {badge}
        ul { {rows.into_iter()} }
        input {
            r#type: "text",
            value: "{text}",
            tabindex: "-1",
            autofocus: true,
            draggable: "false",
            disabled: on(),
            "data-focused": on().then_some("true"),
            style: "--progress: {p};",
            oninput: move |evt| text.set(evt.value()),
            onkeydown: move |evt| on_key(evt),
            onfocusin: move |_| on.set(true),
            onfocusout: move |_| on.set(false),
            ondoubleclick: move |evt: MouseEvent| {
                let _ = (evt.client_coordinates().x, evt.trigger_button(), evt.held_buttons());
                evt.stop_propagation();
            },
            onpointerdown: move |evt: PointerEvent| {
                let _ = (evt.pointer_type(), evt.pointer_id(), evt.is_primary());
            },
            onwheel: move |evt| wheel.set(evt.delta().strip_units().y),
            onanimationend: move |evt| {
                let _ = evt.animation_name();
            },
        }
        input { r#type: "checkbox", checked: on(), oninput: move |evt| on.set(evt.checked()) }
        svg { view_box: "0 0 24 24", fill: "none", stroke_width: "1.4", stroke_linecap: "round",
            clipPath { id: "{clip}", path { d: "M0 0h4" } }
            g { clip_path: "url(#{clip})", circle { cx: "12", cy: "12", r: "9.5" } }
        }
    }
}

#[allow(non_snake_case)]
fn FormsRoot() -> Element {
    rsx! {
        Provider { track: "t1",
            Forms { error: None, tab: Tab::B, on_change: move |_value: String| {}, can_drop: move |id: String| id == "x" }
        }
    }
}

#[test]
fn the_remaining_forms_render() {
    let mut dom = VirtualDom::new(FormsRoot);
    let edits = dom.rebuild_to_vec().edits;
    let attribute = |wanted: &str| {
        edits.iter().any(|edit| matches!(edit, Mutation::SetAttribute { name, .. } if *name == wanted))
    };
    assert!(attribute("aria-label"));
    assert!(attribute("data-track"), "the context reached the consumer");
    assert!(attribute("clip-path"));
    let listeners: Vec<&str> = edits
        .iter()
        .filter_map(|edit| match edit {
            Mutation::NewEventListener { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    for name in ["input", "keydown", "focusin", "focusout", "dblclick", "pointerdown", "wheel", "animationend"] {
        assert!(listeners.contains(&name), "{name}: {listeners:?}");
    }
}
