//! `useFocusable` and `FocusContext` (`@noriginmedia/norigin-spatial-navigation-react` 3.3.0, `useFocusable.ts`
//! and `useFocusContext.ts`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;

use crate::dom::{use_node_ref, NodeRef};
use crate::react::{cleanup, no_cleanup, set_if_changed, use_effect_with, use_memo_with, use_mount};
use crate::window_local::WindowLocal;

use super::service::{service, AddFocusablePayload, SpatialNavigationService, UpdateFocusablePayload};
use super::types::{
    ArrowPressHandler, ArrowReleaseHandler, Direction, EnterPressHandler, EnterReleaseHandler, FocusDetails,
    FocusHandler, NextFocusResolver, ROOT_FOCUS_KEY,
};

/// The options of [`use_focusable`]. Every field is optional; `None` is Norigin's default.
///
/// PORT-NOTE: `extraProps` is gone. It was an object handed back to every handler as an argument; a Rust closure
/// captures what it needs, so the handlers take one argument less than the originals
/// (`onEnterPress(props, details)` is `on_enter_press(details)`).
#[derive(Clone, Default)]
pub struct UseFocusableConfig {
    /// `None` (or empty): generated (`"sn:focusable-item-N"`).
    pub focus_key: Option<String>,
    /// Default true. `Some(false)`: registered, but skipped by navigation.
    pub focusable: Option<bool>,
    /// Default true: a container gives the focus back to the child that had it last.
    pub save_last_focused_child: Option<bool>,
    /// Default false. `Some(true)`: `has_focused_child` is kept up to date.
    pub track_children: Option<bool>,
    /// Default true: when the focused component is removed, its parent container takes the focus.
    pub auto_restore_focus: Option<bool>,
    /// Default false. `Some(true)`: a candidate when the focus is asked for without a target.
    pub force_focus: Option<bool>,
    /// Default false. `Some(true)`: navigation does not leave this container.
    pub is_focus_boundary: Option<bool>,
    /// The directions the boundary holds in (`None`: all of them).
    pub focus_boundary_directions: Option<Vec<Direction>>,
    /// The child a container focuses first, unless it remembers a last focused one.
    pub preferred_child_focus_key: Option<String>,
    pub on_enter_press: Option<EnterPressHandler>,
    pub on_enter_release: Option<EnterReleaseHandler>,
    /// Returning `false` consumes the press.
    pub on_arrow_press: Option<ArrowPressHandler>,
    pub on_arrow_release: Option<ArrowReleaseHandler>,
    pub on_focus: Option<FocusHandler>,
    pub on_blur: Option<FocusHandler>,
}

/// The options of `useFocusable` the renderer does not use (kept out of [`UseFocusableConfig`], whose fields are
/// the renderer's contract): pass them to [`use_focusable_with`].
#[derive(Clone)]
pub struct UseFocusableExtras {
    /// A container's own choice of the next child for a direction, instead of the geometry.
    pub next_focus_resolver: Option<NextFocusResolver>,
    /// When false, direct children of this component are not measured during navigation or
    /// `update_all_layouts`. Only meaningful together with `next_focus_resolver`, since default coordinate-based
    /// navigation requires fresh child layouts.
    pub measure_children_layout: bool,
    /// Accessibility label for this focusable component. When focus lands on a leaf node, the labels of all
    /// newly-entered parent regions (in tree order) are concatenated with the leaf's own label and passed to the
    /// `on_utter_text` callback provided during `init_with()`.
    pub accessibility_label: Option<String>,
}

impl Default for UseFocusableExtras {
    fn default() -> Self {
        Self {
            next_focus_resolver: None,
            measure_children_layout: true,
            accessibility_label: None,
        }
    }
}

/// What [`use_focusable`] returns.
#[derive(Clone, PartialEq)]
pub struct UseFocusableResult {
    /// The original's `ref`: put `"data-ref": "{node}"` on the component's element.
    pub node: NodeRef,
    /// The component is the focused one.
    pub focused: bool,
    /// A descendant is the focused one (only kept up to date with `track_children`).
    pub has_focused_child: bool,
    /// Either the same focus key as passed in, or the generated one.
    pub focus_key: String,
    /// `focusSelf(details?)`: `focus_self.call(FocusDetails::default())`.
    pub focus_self: Callback<FocusDetails>,
}

/// The value of `<FocusContext.Provider>`.
#[derive(Clone, PartialEq)]
struct FocusContextValue(String);

/// `<FocusContext.Provider value={focusKey}>`: the focusables rendered inside are children of `value`.
#[component]
pub fn FocusContext(#[props(into)] value: String, children: Element) -> Element {
    let mut context = use_context_provider(|| Signal::new(FocusContextValue(value.clone())));
    set_if_changed(&mut context, FocusContextValue(value));
    rsx! {
        {children}
    }
}

/// `useFocusContext()` / `useContext(FocusContext)`: the focus key of the nearest [`FocusContext`] above;
/// [`ROOT_FOCUS_KEY`] outside any.
pub fn use_focus_context() -> String {
    try_use_context::<Signal<FocusContextValue>>()
        .map(|context| context.read().0.clone())
        .unwrap_or_else(|| ROOT_FOCUS_KEY.to_string())
}

static ID_COUNTER: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

/// lodash `uniqueId(prefix)`.
fn unique_id(prefix: &str) -> String {
    let id = ID_COUNTER.get() + 1;
    ID_COUNTER.set(id);
    format!("{prefix}{id}")
}

/// A component that has rendered `use_focusable` and not registered yet (see
/// `SpatialNavigationService::when_mounted`). Settled when the component registers, or when it is dropped before
/// it could.
struct MountTicket {
    service: Rc<SpatialNavigationService>,
    settled: Cell<bool>,
    /// The component's place in the registration order.
    order: u64,
}

impl MountTicket {
    fn new() -> Self {
        let service = service();
        service.mount_pending();
        let order = service.next_order();
        Self {
            service,
            settled: Cell::new(false),
            order,
        }
    }

    fn settle(&self) {
        if !self.settled.replace(true) {
            self.service.mount_settled();
        }
    }
}

impl Drop for MountTicket {
    fn drop(&mut self) {
        self.settle();
    }
}

/// What the update effect compares: React compared the callbacks by identity, and so does this.
struct UpdateDeps {
    focus_key: String,
    preferred_child_focus_key: Option<String>,
    focusable: bool,
    is_focus_boundary: bool,
    focus_boundary_directions: Option<Vec<Direction>>,
    next_focus_resolver: Option<NextFocusResolver>,
    measure_children_layout: bool,
    on_enter_press: Option<EnterPressHandler>,
    on_enter_release: Option<EnterReleaseHandler>,
    on_arrow_press: Option<ArrowPressHandler>,
    on_arrow_release: Option<ArrowReleaseHandler>,
    on_focus: Option<FocusHandler>,
    on_blur: Option<FocusHandler>,
    accessibility_label: Option<String>,
}

fn same_handler<T: ?Sized>(a: &Option<Rc<T>>, b: &Option<Rc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

impl PartialEq for UpdateDeps {
    fn eq(&self, other: &Self) -> bool {
        self.focus_key == other.focus_key
            && self.preferred_child_focus_key == other.preferred_child_focus_key
            && self.focusable == other.focusable
            && self.is_focus_boundary == other.is_focus_boundary
            && self.focus_boundary_directions == other.focus_boundary_directions
            && same_handler(&self.next_focus_resolver, &other.next_focus_resolver)
            && self.measure_children_layout == other.measure_children_layout
            && same_handler(&self.on_enter_press, &other.on_enter_press)
            && same_handler(&self.on_enter_release, &other.on_enter_release)
            && same_handler(&self.on_arrow_press, &other.on_arrow_press)
            && same_handler(&self.on_arrow_release, &other.on_arrow_release)
            && same_handler(&self.on_focus, &other.on_focus)
            && same_handler(&self.on_blur, &other.on_blur)
            && self.accessibility_label == other.accessibility_label
    }
}

// The defaults of `useFocusable`: `noop`, and `() => true` for onArrowPress.
fn enter_press_or_noop(handler: Option<EnterPressHandler>) -> EnterPressHandler {
    handler.unwrap_or_else(|| Rc::new(|_| {}))
}

fn enter_release_or_noop(handler: Option<EnterReleaseHandler>) -> EnterReleaseHandler {
    handler.unwrap_or_else(|| Rc::new(|| {}))
}

fn arrow_press_or_true(handler: Option<ArrowPressHandler>) -> ArrowPressHandler {
    handler.unwrap_or_else(|| Rc::new(|_, _| true))
}

fn arrow_release_or_noop(handler: Option<ArrowReleaseHandler>) -> ArrowReleaseHandler {
    handler.unwrap_or_else(|| Rc::new(|_| {}))
}

fn focus_or_noop(handler: Option<FocusHandler>) -> FocusHandler {
    handler.unwrap_or_else(|| Rc::new(|_, _| {}))
}

/// `useFocusable(config)`: make the calling component a focusable of the engine.
///
/// The component registers when it mounts (its parent is the nearest [`FocusContext`] above it) and unregisters
/// when it unmounts; `focused` / `has_focused_child` re-render it when they change. A container wraps its
/// children in `FocusContext { value: focus_key, .. }`.
///
/// ```ignore
/// let focusable = use_focusable(UseFocusableConfig {
///     focus_key: Some(row_focus_key(&id)),
///     track_children: Some(true),
///     ..Default::default()
/// });
/// rsx! {
///     FocusContext { value: focusable.focus_key.clone(),
///         div { "data-ref": "{focusable.node}", class: "row", {children} }
///     }
/// }
/// ```
pub fn use_focusable(config: UseFocusableConfig) -> UseFocusableResult {
    use_focusable_with(config, UseFocusableExtras::default())
}

/// [`use_focusable`] with the options the renderer does not use.
pub fn use_focusable_with(config: UseFocusableConfig, extras: UseFocusableExtras) -> UseFocusableResult {
    let UseFocusableConfig {
        focus_key: prop_focus_key,
        focusable,
        save_last_focused_child,
        track_children,
        auto_restore_focus,
        force_focus,
        is_focus_boundary,
        focus_boundary_directions,
        preferred_child_focus_key,
        on_enter_press,
        on_enter_release,
        on_arrow_press,
        on_arrow_release,
        on_focus,
        on_blur,
    } = config;
    let focusable = focusable.unwrap_or(true);
    let save_last_focused_child = save_last_focused_child.unwrap_or(true);
    let track_children = track_children.unwrap_or(false);
    let auto_restore_focus = auto_restore_focus.unwrap_or(true);
    let force_focus = force_focus.unwrap_or(false);
    let is_focus_boundary = is_focus_boundary.unwrap_or(false);

    let node = use_node_ref();

    let focused = use_signal(|| false);
    let has_focused_child = use_signal(|| false);

    let parent_focus_key = use_focus_context();

    // Either using the propFocusKey passed in, or generating a random one
    let focus_key = use_memo_with(prop_focus_key, |prop_focus_key| match prop_focus_key {
        Some(focus_key) if !focus_key.is_empty() => focus_key.clone(),
        _ => unique_id("sn:focusable-item-"),
    });

    let focus_self = {
        let focus_key = focus_key.clone();
        use_callback(move |focus_details: FocusDetails| {
            service().set_focus(&focus_key, focus_details);
        })
    };

    let ticket = use_hook(|| Rc::new(MountTicket::new()));

    let deps = UpdateDeps {
        focus_key: focus_key.clone(),
        preferred_child_focus_key,
        focusable,
        is_focus_boundary,
        focus_boundary_directions,
        next_focus_resolver: extras.next_focus_resolver,
        measure_children_layout: extras.measure_children_layout,
        on_enter_press,
        on_enter_release,
        on_arrow_press,
        on_arrow_release,
        on_focus,
        on_blur,
        accessibility_label: extras.accessibility_label,
    };

    // The values of the first render: the registration is made once, as the original's `useEffect(.., [])`.
    let registration = use_hook(|| {
        Rc::new(RefCell::new(Some(AddFocusablePayload {
            focus_key: focus_key.clone(),
            node: Some(node),
            parent_focus_key: parent_focus_key.clone(),
            preferred_child_focus_key: deps.preferred_child_focus_key.clone(),
            next_focus_resolver: deps.next_focus_resolver.clone(),
            measure_children_layout: deps.measure_children_layout,
            on_enter_press: enter_press_or_noop(deps.on_enter_press.clone()),
            on_enter_release: enter_release_or_noop(deps.on_enter_release.clone()),
            on_arrow_press: arrow_press_or_true(deps.on_arrow_press.clone()),
            on_arrow_release: arrow_release_or_noop(deps.on_arrow_release.clone()),
            on_focus: focus_or_noop(deps.on_focus.clone()),
            on_blur: focus_or_noop(deps.on_blur.clone()),
            // Filled in by the effect (they need its `alive` flag).
            on_update_focus: Rc::new(|_| {}),
            on_update_has_focused_child: Rc::new(|_| {}),
            save_last_focused_child,
            track_children,
            is_focus_boundary,
            focus_boundary_directions: deps.focus_boundary_directions.clone(),
            auto_restore_focus,
            force_focus,
            focusable,
            accessibility_label: deps.accessibility_label.clone(),
            order: Some(ticket.order),
        })))
    });
    {
        let ticket = ticket.clone();
        use_mount(move || {
            let Some(payload) = registration.borrow_mut().take() else {
                return no_cleanup();
            };
            let service = ticket.service.clone();
            // The signals die with the component; the engine must not write them once it is gone. (React
            // ignored a `setState` on an unmounted component.)
            let alive = Rc::new(Cell::new(true));
            let focus_key = payload.focus_key.clone();
            service.add_focusable(AddFocusablePayload {
                on_update_focus: {
                    let alive = alive.clone();
                    Rc::new(move |is_focused: bool| {
                        let mut focused = focused;
                        if alive.get() {
                            set_if_changed(&mut focused, is_focused);
                        }
                    })
                },
                on_update_has_focused_child: {
                    let alive = alive.clone();
                    Rc::new(move |is_focused: bool| {
                        let mut has_focused_child = has_focused_child;
                        if alive.get() {
                            set_if_changed(&mut has_focused_child, is_focused);
                        }
                    })
                },
                ..payload
            });
            // Registered: focus requests that were waiting for this component can go on.
            ticket.settle();
            cleanup(move || {
                alive.set(false);
                service.remove_focusable(&focus_key);
            })
        });
    }

    use_effect_with(deps, move |deps| {
        service().update_focusable(
            &deps.focus_key,
            UpdateFocusablePayload {
                node: Some(node),
                preferred_child_focus_key: deps.preferred_child_focus_key.clone(),
                focusable: deps.focusable,
                is_focus_boundary: deps.is_focus_boundary,
                focus_boundary_directions: deps.focus_boundary_directions.clone(),
                next_focus_resolver: deps.next_focus_resolver.clone(),
                measure_children_layout: deps.measure_children_layout,
                on_enter_press: enter_press_or_noop(deps.on_enter_press.clone()),
                on_enter_release: enter_release_or_noop(deps.on_enter_release.clone()),
                on_arrow_press: arrow_press_or_true(deps.on_arrow_press.clone()),
                on_arrow_release: arrow_release_or_noop(deps.on_arrow_release.clone()),
                on_focus: focus_or_noop(deps.on_focus.clone()),
                on_blur: focus_or_noop(deps.on_blur.clone()),
                accessibility_label: deps.accessibility_label.clone(),
            },
        );
    });

    UseFocusableResult {
        node,
        focused: focused(),
        has_focused_child: has_focused_child(),
        focus_key, // returns either the same focusKey as passed in, or generated one
        focus_self,
    }
}
