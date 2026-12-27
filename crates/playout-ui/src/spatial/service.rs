//! `SpatialNavigationService` (core, `SpatialNavigation.ts`): the registry of focusable components and the
//! navigation between them. One per window ([`service`]).
//!
//! The original's methods were `async` and its layout adapter answered with promises, so the shape carries over:
//! what was `await` is `.await`, what was started and not awaited (`this.setImmediateFocus(..)` in `smartNavigate`,
//! the `getNodeLayoutByFocusKey(..).then(..)` that delivers `onFocus`) is [`SpatialNavigationService::start`]ed.
//! What differs is why an `await` takes time: measuring is a round trip to the WebView here, where it was a
//! synchronous DOM read wrapped in a promise. The `PORT-NOTE`s below mark what that changes.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::rc::Rc;
use std::str::FromStr;
use std::task::Context;

use futures::channel::oneshot;
use futures::future::LocalBoxFuture;
use indexmap::IndexMap;

use crate::dom::NodeRef;
use crate::rt::{self, Timer};
use crate::window_local::WindowLocal;

use super::adapter::{
    AdapterOptions, BaseWebAdapter, DomNodeFocusOptions, GetBoundingClientRectAdapter, KeyCodes,
    KeyEventListeners, LayoutAdapter, MeasureTarget,
};
use super::geometry::{
    get_child_closest_to_origin, siblings_in_direction, sort_siblings_by_priority, DistanceCalculationFunction,
    DistanceCalculationMethod, WritingDirection,
};
use super::scheduler::{hop, Scheduler, Task};
use super::types::{
    ArrowPressHandler, ArrowReleaseHandler, Direction, EnterPressHandler, EnterReleaseHandler, FocusDetails,
    FocusHandler, FocusableComponentLayout, FocusableSibling, InitConfig, KeyMap, KeyPressDetails,
    NextFocusResolver, UpdateFocusHandler, UtterTextHandler, KEY_ENTER, ROOT_FOCUS_KEY,
};

/// The focused component was removed: its parent container gets the focus this much later, so that several
/// children unmounting in one render cycle restore the focus once.
pub const AUTO_RESTORE_FOCUS_DELAY: u64 = 300;
/// A layout measured less than this many milliseconds ago is not measured again by a navigation (60fps).
pub const LAYOUT_STALE_TIME: i64 = 16;
/// How long a focus request waits for components that rendered but have not registered yet (see
/// [`SpatialNavigationService::when_mounted`]) before it goes ahead without them.
pub const MOUNT_GATE_TIMEOUT_MS: u64 = 100;

static SERVICE: WindowLocal<SpatialNavigationService> = WindowLocal::new(SpatialNavigationService::new);

/// The focus engine of the current window (the `SpatialNavigation` singleton of the original).
pub fn service() -> Rc<SpatialNavigationService> {
    SERVICE.handle()
}

/// What `addFocusable` takes: everything the engine knows about one focusable component.
#[derive(Clone)]
pub struct AddFocusablePayload {
    pub focus_key: String,
    pub node: Option<NodeRef>,
    pub parent_focus_key: String,
    pub on_enter_press: EnterPressHandler,
    pub on_enter_release: EnterReleaseHandler,
    pub on_arrow_press: ArrowPressHandler,
    pub on_arrow_release: ArrowReleaseHandler,
    pub on_focus: FocusHandler,
    pub on_blur: FocusHandler,
    pub on_update_focus: UpdateFocusHandler,
    pub on_update_has_focused_child: UpdateFocusHandler,
    pub save_last_focused_child: bool,
    pub track_children: bool,
    pub preferred_child_focus_key: Option<String>,
    pub auto_restore_focus: bool,
    pub force_focus: bool,
    pub focusable: bool,
    pub is_focus_boundary: bool,
    pub focus_boundary_directions: Option<Vec<Direction>>,
    pub accessibility_label: Option<String>,
    pub next_focus_resolver: Option<NextFocusResolver>,
    pub measure_children_layout: bool,
    /// Where the component stands among the registered ones ([`SpatialNavigationService::next_order`]); `None`:
    /// after everything registered so far.
    pub(crate) order: Option<u64>,
}

impl AddFocusablePayload {
    /// A focusable with `useFocusable`'s defaults and handlers that do nothing.
    pub fn new(focus_key: impl Into<String>, parent_focus_key: impl Into<String>) -> Self {
        Self {
            focus_key: focus_key.into(),
            node: None,
            parent_focus_key: parent_focus_key.into(),
            on_enter_press: Rc::new(|_| {}),
            on_enter_release: Rc::new(|| {}),
            on_arrow_press: Rc::new(|_, _| true),
            on_arrow_release: Rc::new(|_| {}),
            on_focus: Rc::new(|_, _| {}),
            on_blur: Rc::new(|_, _| {}),
            on_update_focus: Rc::new(|_| {}),
            on_update_has_focused_child: Rc::new(|_| {}),
            save_last_focused_child: true,
            track_children: false,
            preferred_child_focus_key: None,
            auto_restore_focus: true,
            force_focus: false,
            focusable: true,
            is_focus_boundary: false,
            focus_boundary_directions: None,
            accessibility_label: None,
            next_focus_resolver: None,
            measure_children_layout: true,
            order: None,
        }
    }
}

/// `FocusableComponentUpdatePayload`: what a re-render may change about a registered component.
#[derive(Clone)]
pub struct UpdateFocusablePayload {
    pub node: Option<NodeRef>,
    pub preferred_child_focus_key: Option<String>,
    pub focusable: bool,
    pub is_focus_boundary: bool,
    pub focus_boundary_directions: Option<Vec<Direction>>,
    pub on_enter_press: EnterPressHandler,
    pub on_enter_release: EnterReleaseHandler,
    pub on_arrow_press: ArrowPressHandler,
    pub on_arrow_release: ArrowReleaseHandler,
    pub on_focus: FocusHandler,
    pub on_blur: FocusHandler,
    pub accessibility_label: Option<String>,
    pub next_focus_resolver: Option<NextFocusResolver>,
    pub measure_children_layout: bool,
}

/// The options of `init()` that are not in the renderer's contract struct ([`InitConfig`]).
#[derive(Clone, Default)]
pub struct InitExtras {
    /// `layoutAdapter`: how the engine reaches the page (default: [`BaseWebAdapter`]).
    pub layout_adapter: Option<Rc<dyn LayoutAdapter>>,
    pub dom_node_focus_options: Option<DomNodeFocusOptions>,
    /// Default: corners.
    pub distance_calculation_method: Option<DistanceCalculationMethod>,
    pub custom_distance_calculation_function: Option<DistanceCalculationFunction>,
    /// Called with the accessibility labels to speak when the focus changes.
    pub on_utter_text: Option<UtterTextHandler>,
    /// When a focusable is added whose focus key was already set as the current focus key (`set_focus` was
    /// called before the component mounted), automatically focus it. Default: true.
    pub focus_on_preset_key: Option<bool>,
}

/// The argument of `setThrottle()`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetThrottleOptions {
    /// Default: 0 (no throttle).
    pub throttle: Option<u32>,
    /// Default: false.
    pub throttle_keypresses: Option<bool>,
}

struct FocusableComponent {
    /// The identity of this registration (the object identity of the original's component record): a focus key
    /// that was removed and added again is a different one.
    uid: u64,
    /// Position among the registered components (see [`component_rank`]).
    rank: (u8, u64),
    /// The page has been asked where the component stands in the document (see [`State::put_in_document_order`]).
    placed: bool,
    focus_key: String,
    node: Option<NodeRef>,
    parent_focus_key: String,
    on_enter_press: EnterPressHandler,
    on_enter_release: EnterReleaseHandler,
    on_arrow_press: ArrowPressHandler,
    on_arrow_release: ArrowReleaseHandler,
    on_focus: FocusHandler,
    on_blur: FocusHandler,
    on_update_focus: UpdateFocusHandler,
    on_update_has_focused_child: UpdateFocusHandler,
    next_focus_resolver: Option<NextFocusResolver>,
    measure_children_layout: bool,
    save_last_focused_child: bool,
    track_children: bool,
    preferred_child_focus_key: Option<String>,
    focusable: bool,
    is_focus_boundary: bool,
    focus_boundary_directions: Option<Vec<Direction>>,
    auto_restore_focus: bool,
    force_focus: bool,
    accessibility_label: Option<String>,
    last_focused_child_key: Option<String>,
    /// `Date.now()` of the last measurement; 0: never, or reset by an update.
    layout_updated_at: i64,
    layout: FocusableComponentLayout,
}

/// What a navigation keeps of a component across an `await`.
#[derive(Clone)]
struct Snapshot {
    uid: u64,
    focus_key: String,
    parent_focus_key: String,
    layout: FocusableComponentLayout,
}

impl FocusableComponent {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            uid: self.uid,
            focus_key: self.focus_key.clone(),
            parent_focus_key: self.parent_focus_key.clone(),
            layout: self.layout.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotifyKind {
    Focus,
    Blur,
}

/// An `onFocus` / `onBlur` to deliver once the component's layout is measured.
struct Notification {
    kind: NotifyKind,
    focus_key: String,
    /// The registration the handler belongs to; `None`: whatever is registered under the key by then.
    uid: Option<u64>,
    details: FocusDetails,
}

/// A focus request that waits for mounting components.
type GatedOperation = Box<dyn FnOnce(&Rc<SpatialNavigationService>)>;

struct State {
    /// When a focusable is added whose focus key was already set as the current focus key, focus it.
    focus_on_preset_key: bool,
    /// Storage for all focusable components.
    focusable_components: IndexMap<String, FocusableComponent>,
    /// Storing current focused key.
    focus_key: Option<String>,
    /// This collection contains focus keys of the elements that are having a child focused. Might be handy for
    /// styling of certain parent components if their child is focused.
    parents_having_focused_child: Vec<String>,
    dom_node_focus_options: DomNodeFocusOptions,
    enabled: bool,
    throttle: u32,
    throttle_keypresses: bool,
    should_focus_dom_node: bool,
    should_use_native_events: bool,
    writing_direction: WritingDirection,
    pressed_keys: HashMap<String, u32>,
    /// Flag used to block key events from this service.
    paused: bool,
    key_map: KeyMap,
    layout_adapter: Rc<dyn LayoutAdapter>,
    /// `Date.now()` of the last keydown the throttle let through (lodash `throttle`, leading edge only).
    key_down_invoked_at: Option<i64>,
    on_utter_text: Option<UtterTextHandler>,
    debug: bool,
    log_index: u32,
    distance_calculation_method: DistanceCalculationMethod,
    custom_distance_calculation_function: Option<DistanceCalculationFunction>,
    /// `window.innerWidth` as of the last measurement (the origin of a right-to-left layout).
    window_inner_width: f64,
    /// The timer of `setFocusDebounced`.
    restore_focus_timer: Option<Timer>,
    next_uid: u64,
    next_order: u64,
    /// Components that rendered `use_focusable` and have not registered yet.
    pending_mounts: u32,
    gated: VecDeque<GatedOperation>,
    gate_timer: Option<Timer>,
    /// Engine futures that have not finished.
    in_flight: u32,
    idle_waiters: Vec<oneshot::Sender<()>>,
    notifications: VecDeque<Notification>,
    notifying: bool,
    /// Components added since the last batch of first measurements: (focus key, uid).
    layout_queue: Vec<(String, u64)>,
    layout_flush_scheduled: bool,
}

/// The focus engine. See the module documentation of [`crate::spatial`].
pub struct SpatialNavigationService {
    scheduler: Rc<Scheduler>,
    state: RefCell<State>,
}

/// The components a measurement also asks the document order of.
enum Placing {
    None,
    /// The ones with this parent focus key: the candidates of a choice that is about to be made.
    Children(String),
    All,
}

impl State {
    /// Sort the registry by the page's answer to [`LayoutAdapter::document_order`]: `components` (focus key, uid)
    /// trade places among themselves, everything else stays where it is. See
    /// [`SpatialNavigationService::next_order`].
    fn put_in_document_order(&mut self, components: Vec<(String, u64)>, places: Vec<Option<u64>>) {
        let mut places = places.into_iter();
        let mut known: Vec<(u64, (u8, u64), String)> = Vec::new();
        for (focus_key, uid) in components {
            let place = places.next().flatten();
            let Some(component) = self.focusable_components.get_mut(&focus_key) else {
                continue;
            };
            if component.uid != uid {
                continue;
            }
            component.placed = true;
            // The integer-like keys come first, by their number, wherever they are in the document.
            if let (Some(place), (1, _)) = (place, component.rank) {
                known.push((place, component.rank, focus_key));
            }
        }
        let mut ranks: Vec<(u8, u64)> = known.iter().map(|(_, rank, _)| *rank).collect();
        ranks.sort_unstable();
        known.sort();
        let mut moved = false;
        for ((_, old_rank, focus_key), rank) in known.into_iter().zip(ranks) {
            if old_rank == rank {
                continue;
            }
            if let Some(component) = self.focusable_components.get_mut(&focus_key) {
                component.rank = rank;
                moved = true;
            }
        }
        if moved {
            self.focusable_components
                .sort_by(|_, a, _, b| a.rank.cmp(&b.rank));
        }
    }
}

/// Counts an engine future from its start to its end (or its drop, when the window closes first).
struct InFlight(Rc<SpatialNavigationService>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.finish_one();
    }
}

/// JavaScript iterates an object's integer-like keys first, in ascending order, and the others in the order they
/// were added. The engine filters and sorts `Object.values(focusableComponents)`, and a stable sort keeps that
/// order among equal candidates, so the order is part of the behaviour.
fn component_rank(focus_key: &str, order: u64) -> (u8, u64) {
    let is_array_index = !focus_key.is_empty()
        && focus_key.len() <= 10
        && focus_key.bytes().all(|byte| byte.is_ascii_digit())
        && (focus_key == "0" || !focus_key.starts_with('0'));
    if is_array_index {
        if let Ok(index) = focus_key.parse::<u64>() {
            if index < u32::MAX as u64 {
                return (0, index);
            }
        }
    }
    (1, order)
}

/// `a.filter((key) => !b.includes(key))` (lodash `difference`).
fn difference(a: &[String], b: &[String]) -> Vec<String> {
    a.iter().filter(|key| !b.contains(key)).cloned().collect()
}

/// A JavaScript string used as a condition: `''` is as good as none.
fn truthy(key: &Option<String>) -> Option<&String> {
    key.as_ref().filter(|key| !key.is_empty())
}

impl SpatialNavigationService {
    fn new() -> Self {
        Self {
            scheduler: Scheduler::new(),
            state: RefCell::new(State {
                focus_on_preset_key: true,
                focusable_components: IndexMap::new(),
                focus_key: None,
                parents_having_focused_child: Vec::new(),
                dom_node_focus_options: DomNodeFocusOptions::default(),
                enabled: false,
                throttle: 0,
                throttle_keypresses: false,
                should_focus_dom_node: false,
                should_use_native_events: false,
                writing_direction: WritingDirection::Ltr,
                pressed_keys: HashMap::new(),
                paused: false,
                key_map: KeyMap::default(),
                layout_adapter: Rc::new(BaseWebAdapter::new()),
                key_down_invoked_at: None,
                on_utter_text: None,
                debug: false,
                log_index: 0,
                distance_calculation_method: DistanceCalculationMethod::Corners,
                custom_distance_calculation_function: None,
                window_inner_width: 0.0,
                restore_focus_timer: None,
                next_uid: 0,
                next_order: 0,
                pending_mounts: 0,
                gated: VecDeque::new(),
                gate_timer: None,
                in_flight: 0,
                idle_waiters: Vec::new(),
                notifications: VecDeque::new(),
                notifying: false,
                layout_queue: Vec::new(),
                layout_flush_scheduled: false,
            }),
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Running the engine's futures
    // -----------------------------------------------------------------------------------------------------------

    /// Start an engine future the way JavaScript starts an `async` function: its body runs right here up to its
    /// first real wait, and the rest continues on the window's task queue.
    fn start(self: &Rc<Self>, future: impl Future<Output = ()> + 'static) {
        self.state.borrow_mut().in_flight += 1;
        let guard = InFlight(self.clone());
        let mut future: LocalBoxFuture<'static, ()> = Box::pin(async move {
            let _guard = guard;
            future.await;
        });
        let waker = futures::task::noop_waker();
        let mut context = Context::from_waker(&waker);
        if future.as_mut().poll(&mut context).is_ready() {
            return;
        }
        if rt::has_runtime() {
            // Polled again by the window with a real waker; a future registers the waker of its latest poll.
            rt::spawn_detached(future);
            return;
        }
        // No window (a plain unit test): nothing to wait for but the engine's own hops.
        for _ in 0..1024 {
            if future.as_mut().poll(&mut context).is_ready() {
                return;
            }
        }
        tracing::warn!("[playout:spatial] an operation could not finish outside a window and was dropped");
    }

    fn finish_one(&self) {
        // Not while the state is borrowed (a future dropped during a borrow cannot happen in the engine's own
        // code; if it ever does, the count is corrected by the next one).
        let Ok(mut state) = self.state.try_borrow_mut() else {
            return;
        };
        state.in_flight = state.in_flight.saturating_sub(1);
        let waiters = if state.in_flight == 0 && state.gated.is_empty() {
            std::mem::take(&mut state.idle_waiters)
        } else {
            Vec::new()
        };
        drop(state);
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }

    /// A future that completes once nothing the engine started is still running: no focus request waiting, no
    /// navigation measuring, no `on_focus` / `on_blur` left to deliver.
    ///
    /// PORT-NOTE: an addition. In the original a navigation resolved within microtasks, so the renderer checked
    /// its outcome on the next macrotask (`setTimeout(.., 0)` after `dispatchAction`). Here a navigation waits for
    /// the page to answer a measurement; code that has to look at the outcome awaits this instead.
    pub fn idle(self: &Rc<Self>) -> impl Future<Output = ()> + 'static {
        let receiver = {
            let mut state = self.state.borrow_mut();
            if state.in_flight == 0 && state.gated.is_empty() {
                None
            } else {
                let (sender, receiver) = oneshot::channel();
                state.idle_waiters.push(sender);
                Some(receiver)
            }
        };
        async move {
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
        }
    }

    fn schedule(self: &Rc<Self>, task: Task) {
        if let Some(future) = self.scheduler.schedule(task) {
            self.start(future);
        }
    }

    /// What `scheduler.bind(fn)` made of the public async methods: run now, or right after the key event that is
    /// being handled.
    fn schedule_priority(self: &Rc<Self>, task: Task) {
        if let Some(future) = self.scheduler.schedule_priority(task) {
            self.start(future);
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // The mount gate
    // -----------------------------------------------------------------------------------------------------------

    /// A place in the registration order, taken when a component first renders `use_focusable`. It holds until the
    /// page has said where the component stands in the document ([`LayoutAdapter::document_order`]).
    ///
    /// PORT-NOTE: React ran the effects of a commit in tree order (what an element holds before the element itself),
    /// so siblings registered in document order and equal candidates resolved to the first in the document. Nothing
    /// on this side has that order: Dioxus runs the effects of one depth in scope-id order, and ids are recycled; it
    /// renders the roots of a fragment and the items of a loop first to last, but the components inside one element
    /// last to first (`VNode::load_placeholders`). So the page is asked, once for the components that registered
    /// together and again with the measurement before each choice; the render order only counts without a page.
    ///
    /// One thing differs from the original: a component that is inserted later, or moved, takes the place it has in
    /// the document, where the original kept it behind everything registered before it.
    pub(crate) fn next_order(&self) -> u64 {
        let mut state = self.state.borrow_mut();
        state.next_order += 1;
        state.next_order
    }

    /// A component rendered `use_focusable` and will register in its mount effect.
    pub(crate) fn mount_pending(&self) {
        self.state.borrow_mut().pending_mounts += 1;
    }

    /// That component registered (or was dropped before it could).
    pub(crate) fn mount_settled(self: &Rc<Self>) {
        let release = {
            let mut state = self.state.borrow_mut();
            state.pending_mounts = state.pending_mounts.saturating_sub(1);
            state.pending_mounts == 0
        };
        if release && rt::has_runtime() {
            self.release_gate();
        }
    }

    /// Run `operation` once every component that has rendered is registered: now, almost always.
    ///
    /// PORT-NOTE: React ran a child's effects before its parent's, so when a screen asked for the focus in its
    /// mount effect its focusable children were already registered and `setFocus(container)` found them. Dioxus
    /// runs the parent's effects first: at that moment the children have rendered but not registered, and the
    /// request would stop at the empty container. Requests made in that window wait for the registrations (which
    /// follow in the same pass); the timeout only guards against a component that never mounts.
    fn when_mounted(self: &Rc<Self>, operation: GatedOperation) {
        let gated = self.state.borrow().pending_mounts > 0 && rt::has_runtime();
        if !gated {
            operation(self);
            return;
        }
        let arm = {
            let mut state = self.state.borrow_mut();
            state.gated.push_back(operation);
            state.gate_timer.is_none()
        };
        if arm {
            let weak = Rc::downgrade(self);
            let timer = rt::set_timeout(MOUNT_GATE_TIMEOUT_MS, move || {
                let Some(this) = weak.upgrade() else { return };
                {
                    let mut state = this.state.borrow_mut();
                    state.gate_timer = None;
                    state.pending_mounts = 0;
                }
                this.log(
                    "whenMounted",
                    "a component did not register in time; going ahead without it",
                );
                this.release_gate();
            });
            self.state.borrow_mut().gate_timer = Some(timer);
        }
    }

    fn release_gate(self: &Rc<Self>) {
        let timer = self.state.borrow_mut().gate_timer.take();
        rt::clear_timeout(timer);
        loop {
            let next = self.state.borrow_mut().gated.pop_front();
            match next {
                Some(operation) => operation(self),
                None => break,
            }
        }
        // A request that ended without starting anything leaves nothing running: tell who waits for that.
        let waiters = {
            let mut state = self.state.borrow_mut();
            if state.in_flight == 0 && state.gated.is_empty() {
                std::mem::take(&mut state.idle_waiters)
            } else {
                Vec::new()
            }
        };
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Set-up
    // -----------------------------------------------------------------------------------------------------------

    fn options(&self) -> AdapterOptions {
        let state = self.state.borrow();
        AdapterOptions {
            should_focus_dom_node: state.should_focus_dom_node,
            dom_node_focus_options: state.dom_node_focus_options,
            should_use_native_events: state.should_use_native_events,
        }
    }

    fn adapter(&self) -> Rc<dyn LayoutAdapter> {
        self.state.borrow().layout_adapter.clone()
    }

    /// `init(options)`: configure and enable the engine. Does nothing when it is already enabled.
    pub fn init(self: &Rc<Self>, config: InitConfig, extras: InitExtras) {
        if self.state.borrow().enabled {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.dom_node_focus_options = extras.dom_node_focus_options.unwrap_or_default();
            state.throttle_keypresses = config.throttle_keypresses;
            state.layout_adapter = match extras.layout_adapter {
                Some(adapter) => adapter,
                None if config.use_get_bounding_client_rect => {
                    tracing::warn!(
                        "useGetBoundingClientRect is deprecated. Please use layoutAdapter API instead."
                    );
                    Rc::new(GetBoundingClientRectAdapter::new())
                }
                None => Rc::new(BaseWebAdapter::new()),
            };
            state.should_focus_dom_node = config.should_focus_dom_node;
            state.should_use_native_events = config.should_use_native_events;
            state.writing_direction = if config.rtl {
                WritingDirection::Rtl
            } else {
                WritingDirection::Ltr
            };
            state.distance_calculation_method = extras.distance_calculation_method.unwrap_or_default();
            state.custom_distance_calculation_function = extras.custom_distance_calculation_function;
            state.on_utter_text = extras.on_utter_text;
            state.focus_on_preset_key = extras.focus_on_preset_key.unwrap_or(true);
            state.debug = config.debug;
            state.throttle = config.throttle;
        }
        self.bind_event_handlers();
        if config.visual_debug {
            // NOT-PORTED: the VisualDebugger (two canvases drawn with the 2D canvas API, redrawn every animation
            // frame). It can only be drawn by a script in the page and the renderer never enables it.
            tracing::warn!(
                "[playout:spatial] visual_debug is not available in this port; use `debug` for the log"
            );
        }
        self.state.borrow_mut().enabled = true;
    }

    /// `setThrottle({ throttle, throttleKeypresses })`: change the key throttle of the engine's own key listener.
    pub fn set_throttle(self: &Rc<Self>, options: SetThrottleOptions) {
        self.state.borrow_mut().throttle_keypresses = options.throttle_keypresses.unwrap_or(false);
        self.unbind_event_handlers();
        self.state.borrow_mut().throttle = options.throttle.unwrap_or(0);
        self.bind_event_handlers();
    }

    /// `destroy()`: forget every component and go back to the disabled state.
    pub fn destroy(self: &Rc<Self>) {
        if !self.state.borrow().enabled {
            return;
        }
        let old = {
            let mut state = self.state.borrow_mut();
            state.enabled = false;
            state.throttle = 0;
            state.throttle_keypresses = false;
            state.focus_key = None;
            state.parents_having_focused_child = Vec::new();
            state.paused = false;
            state.key_map = KeyMap::default();
            state.on_utter_text = None;
            std::mem::take(&mut state.focusable_components)
        };
        // Outside the borrow: the handlers of the components are dropped here.
        drop(old);
        self.unbind_event_handlers();
    }

    /// `getEventType(keyCode)`: the key name the key map gives a key event.
    pub fn get_event_type(&self, codes: &KeyCodes) -> Option<String> {
        let state = self.state.borrow();
        let event_type = state
            .key_map
            .entries()
            .into_iter()
            .find(|(_, code_list)| code_list.iter().any(|entry| codes.matches(entry)))
            .map(|(key, _)| key.to_string());
        event_type
    }

    fn bind_event_handlers(self: &Rc<Self>) {
        // A new throttle starts fresh.
        self.state.borrow_mut().key_down_invoked_at = None;
        let listeners = KeyEventListeners {
            key_for: {
                let weak = Rc::downgrade(self);
                Rc::new(move |codes: &KeyCodes| weak.upgrade().and_then(|this| this.get_event_type(codes)))
            },
            key_down: {
                let weak = Rc::downgrade(self);
                Rc::new(move |key: &str| {
                    if let Some(this) = weak.upgrade() {
                        this.key_down(key);
                    }
                })
            },
            key_up: {
                let weak = Rc::downgrade(self);
                Rc::new(move |key: &str| {
                    if let Some(this) = weak.upgrade() {
                        this.key_up(key);
                    }
                })
            },
        };
        let options = self.options();
        self.adapter().add_event_listeners(listeners, options);
    }

    fn unbind_event_handlers(&self) {
        self.adapter().remove_event_listeners();
    }

    /// A key of the key map went down (`"left"`, `"right"`, `"up"`, `"down"`, `"enter"`): what the engine's own
    /// key listener does, throttle included.
    pub fn key_down(self: &Rc<Self>, key: &str) {
        // Apply throttle only if the option we got is > 0 to avoid limiting the listener to every animation frame.
        // lodash `throttle(listener, wait, { leading: true, trailing: false })`: a call goes through when the
        // last one that did is at least `wait` ago.
        let invoke = {
            let mut state = self.state.borrow_mut();
            if state.throttle == 0 {
                true
            } else {
                let now = rt::date_now();
                let due = match state.key_down_invoked_at {
                    None => true,
                    Some(last) => now - last >= state.throttle as i64 || now < last,
                };
                if due {
                    state.key_down_invoked_at = Some(now);
                }
                due
            }
        };
        if invoke {
            self.key_down_event_listener(key.to_string());
        }
    }

    fn key_down_event_listener(self: &Rc<Self>, key: String) {
        let this = self.clone();
        self.schedule(Box::new(move || {
            Box::pin(async move {
                let details = {
                    let mut state = this.state.borrow_mut();
                    if state.paused {
                        return;
                    }
                    if state.debug {
                        state.log_index += 1;
                    }
                    *state.pressed_keys.entry(key.clone()).or_insert(0) += 1;
                    KeyPressDetails {
                        pressed_keys: state.pressed_keys.clone(),
                    }
                };
                let has_focus_key = truthy(&this.state.borrow().focus_key).is_some();

                if key == KEY_ENTER && has_focus_key {
                    this.on_enter_press(details);
                    return;
                }

                match Direction::from_str(&key) {
                    Ok(direction) => {
                        let prevent_default_navigation = !this.on_arrow_press(direction, details);
                        if prevent_default_navigation {
                            this.log("keyDownEventListener", "default navigation prevented");
                        } else {
                            // PORT-NOTE: the original passed `{ event }` as the focus details; the DOM event
                            // does not exist on this side.
                            this.smart_navigate(direction, None, FocusDetails::default()).await;
                        }
                    }
                    Err(_) => {
                        // Enter with nothing focused. The original fell through to `smartNavigate('enter')`,
                        // which has no current component and so only tries the force-focusable ones.
                        this.focus_forced("smartNavigate").await;
                    }
                }
            })
        }));
    }

    /// A key of the key map was released.
    pub fn key_up(self: &Rc<Self>, key: &str) {
        let key = key.to_string();
        let this = self.clone();
        // When throttling then make sure to only throttle key down and cancel any queued functions in case of
        // key up.
        self.schedule(Box::new(move || {
            Box::pin(async move {
                let has_focus_key = {
                    let mut state = this.state.borrow_mut();
                    state.pressed_keys.remove(&key);
                    if state.throttle > 0 && !state.throttle_keypresses {
                        state.key_down_invoked_at = None;
                    }
                    truthy(&state.focus_key).is_some()
                };
                if key == KEY_ENTER && has_focus_key {
                    this.on_enter_release();
                }
                if has_focus_key {
                    if let Ok(direction) = Direction::from_str(&key) {
                        this.on_arrow_release(direction);
                    }
                }
            })
        }));
    }

    // -----------------------------------------------------------------------------------------------------------
    // Presses on the focused component
    // -----------------------------------------------------------------------------------------------------------

    fn focused_component<R>(&self, read: impl FnOnce(&FocusableComponent) -> R) -> Option<R> {
        let state = self.state.borrow();
        let focus_key = state.focus_key.as_ref()?;
        state.focusable_components.get(focus_key).map(read)
    }

    /// The focused component's `on_enter_press`.
    pub fn on_enter_press(&self, keys_details: KeyPressDetails) {
        // Guard against last-focused component being unmounted at time of onEnterPress (e.g due to UI fading out)
        let Some((focusable, handler)) = self.focused_component(|c| (c.focusable, c.on_enter_press.clone()))
        else {
            self.log("onEnterPress", "noComponent");
            return;
        };
        // Suppress onEnterPress if the last-focused item happens to lose its 'focused' status.
        if !focusable {
            self.log("onEnterPress", "componentNotFocusable");
            return;
        }
        handler(keys_details);
    }

    /// The focused component's `on_enter_release`.
    pub fn on_enter_release(&self) {
        let Some((focusable, handler)) = self.focused_component(|c| (c.focusable, c.on_enter_release.clone()))
        else {
            self.log("onEnterRelease", "noComponent");
            return;
        };
        if !focusable {
            self.log("onEnterRelease", "componentNotFocusable");
            return;
        }
        handler();
    }

    /// The focused component's `on_arrow_press`: `false` when it consumed the press (navigation must not run),
    /// `true` otherwise, also when nothing is focused.
    pub fn on_arrow_press(&self, direction: Direction, keys_details: KeyPressDetails) -> bool {
        // Guard against last-focused component being unmounted at time of onArrowPress (e.g due to UI fading out)
        let Some(handler) = self.focused_component(|c| c.on_arrow_press.clone()) else {
            self.log("onArrowPress", "noComponent");
            return true;
        };
        // It's okay to navigate AWAY from an item that has lost its 'focused' status, so we don't inspect
        // component.focusable.
        handler(direction, keys_details)
    }

    /// The focused component's `on_arrow_release`.
    pub fn on_arrow_release(&self, direction: Direction) {
        let Some((focusable, handler)) = self.focused_component(|c| (c.focusable, c.on_arrow_release.clone()))
        else {
            self.log("onArrowRelease", "noComponent");
            return;
        };
        if !focusable {
            self.log("onArrowRelease", "componentNotFocusable");
            return;
        }
        handler(direction);
    }

    // -----------------------------------------------------------------------------------------------------------
    // Navigation
    // -----------------------------------------------------------------------------------------------------------

    /// Move focus by direction, if you can't use buttons or focusing by key.
    ///
    /// `navigate_by_direction(Direction::Right, ..)`: the focus is moved to right. Returns at once; the move
    /// itself happens after the layouts are measured (see [`SpatialNavigationService::idle`]).
    pub fn navigate_by_direction(self: &Rc<Self>, direction: Direction, focus_details: FocusDetails) {
        self.when_mounted(Box::new(move |service| {
            let this = service.clone();
            service.schedule_priority(Box::new(move || {
                Box::pin(async move {
                    {
                        let state = this.state.borrow();
                        if state.paused || !state.enabled {
                            return;
                        }
                    }
                    this.log("navigateByDirection", &format!("direction {direction}"));
                    this.smart_navigate(direction, None, focus_details).await;
                })
            }));
        }));
    }

    /// Several force-focusable components that nothing has been measured of yet would all be equally near the
    /// corner, in an order that is not the document's: measure them before one is chosen.
    async fn measure_new_forced_components(self: &Rc<Self>) {
        let focus_keys: Vec<String> = {
            let state = self.state.borrow();
            let forced: Vec<&FocusableComponent> = state
                .focusable_components
                .values()
                .filter(|component| component.focusable && component.force_focus)
                .collect();
            if forced.len() < 2 || forced.iter().all(|component| component.placed) {
                return;
            }
            forced
                .iter()
                .map(|component| component.focus_key.clone())
                .collect()
        };
        self.update_layouts(focus_keys, Placing::All).await;
    }

    async fn focus_forced(self: &Rc<Self>, function_name: &str) {
        self.measure_new_forced_components().await;
        match self.get_forced_focus_key() {
            Some(forced_key) => self.set_immediate_focus(forced_key, FocusDetails::default()),
            None => self.log(
                function_name,
                "Aborted due to missing current component and force-focusable key",
            ),
        }
    }

    /// This function navigates between siblings OR goes up by the Tree, based on the direction.
    async fn smart_navigate(
        self: &Rc<Self>,
        direction: Direction,
        from_parent_focus_key: Option<String>,
        focus_details: FocusDetails,
    ) {
        // The original recursed into itself to go up one level; a loop does the same without a boxed future.
        let mut from_parent_focus_key = from_parent_focus_key;
        loop {
            self.log("smartNavigate", &format!("direction {direction}"));
            self.log(
                "smartNavigate",
                &format!("fromParentFocusKey {from_parent_focus_key:?}"),
            );

            let current = {
                let state = self.state.borrow();
                self.log_state(&state, "smartNavigate", &format!("this.focusKey {:?}", state.focus_key));
                truthy(&from_parent_focus_key)
                    .or(state.focus_key.as_ref())
                    .and_then(|key| state.focusable_components.get(key))
                    .map(FocusableComponent::snapshot)
            };

            // When there's no currently focused component, an attempt is made, to force focus one of the
            // Focusable Containers, that have "forceFocus" flag enabled.
            if truthy(&from_parent_focus_key).is_none() && current.is_none() {
                self.focus_forced("smartNavigate").await;
                // Current component is null (e.g. nothing to navigate from)
                return;
            }
            let Some(current) = current else { return };
            self.log("smartNavigate", &format!("currentComponent {}", current.focus_key));

            let parent_focus_key = current.parent_focus_key.clone();
            let (next_focus_resolver, measure_children_layout) = {
                let state = self.state.borrow();
                match state.focusable_components.get(&parent_focus_key) {
                    Some(parent) => (parent.next_focus_resolver.clone(), parent.measure_children_layout),
                    None => (None, true),
                }
            };

            if measure_children_layout {
                // PORT-NOTE: the original measured the current component, then its siblings that were measured
                // more than LAYOUT_STALE_TIME ago, in two steps of one tick. Both go to the page in one request
                // here: it is the same page state, in one round trip instead of two.
                let threshold = rt::date_now() - LAYOUT_STALE_TIME;
                let mut to_measure = vec![current.focus_key.clone()];
                {
                    let state = self.state.borrow();
                    to_measure.extend(
                        state
                            .focusable_components
                            .values()
                            .filter(|component| {
                                component.parent_focus_key == parent_focus_key
                                    && component.focusable
                                    && component.layout_updated_at <= threshold
                                    && component.focus_key != current.focus_key
                            })
                            .map(|component| component.focus_key.clone()),
                    );
                }
                self.update_layouts(to_measure, Placing::Children(parent_focus_key.clone()))
                    .await;
            }

            let (layout, writing_direction, method, custom, debug) = {
                let state = self.state.borrow();
                let layout = match state.focusable_components.get(&current.focus_key) {
                    Some(component) if component.uid == current.uid => component.layout.clone(),
                    // Removed while it was measured: the original kept navigating from the record it held.
                    _ => current.layout.clone(),
                };
                (
                    layout,
                    state.writing_direction,
                    state.distance_calculation_method,
                    state.custom_distance_calculation_function.clone(),
                    state.debug,
                )
            };

            let next_focus_key: Option<String> = if let Some(next_focus_resolver) = next_focus_resolver {
                let siblings: Vec<FocusableSibling> = {
                    let state = self.state.borrow();
                    state
                        .focusable_components
                        .values()
                        .filter(|component| component.parent_focus_key == parent_focus_key && component.focusable)
                        .map(|component| FocusableSibling {
                            focus_key: component.focus_key.clone(),
                            layout: component.layout.clone(),
                        })
                        .collect()
                };
                let next = next_focus_resolver(direction, &current.focus_key, &siblings);
                if debug {
                    if let Some(next) = &next {
                        if !siblings.iter().any(|sibling| &sibling.focus_key == next) {
                            tracing::warn!(
                                "nextFocusResolver returned an invalid component. This will result in lost focus. \
                                 Check the \"nextFocusResolver\" implementation in component with focusKey: \
                                 {parent_focus_key}"
                            );
                        }
                    }
                    self.log(
                        "smartNavigate",
                        &format!("navigation overridden by nextFocusResolver {next:?}"),
                    );
                }
                next
            } else {
                let siblings: Vec<(String, FocusableComponentLayout)> = {
                    let state = self.state.borrow();
                    state
                        .focusable_components
                        .values()
                        .filter(|component| {
                            component.parent_focus_key == parent_focus_key
                                && component.focus_key != current.focus_key
                                && component.focusable
                        })
                        .map(|component| (component.focus_key.clone(), component.layout.clone()))
                        .collect()
                };
                let focusable_sibling_count = if debug && !measure_children_layout {
                    let state = self.state.borrow();
                    state
                        .focusable_components
                        .values()
                        .filter(|component| component.parent_focus_key == parent_focus_key && component.focusable)
                        .count()
                } else {
                    0
                };
                if focusable_sibling_count >= 2 {
                    tracing::warn!(
                        "measureChildrenLayout is false but no nextFocusResolver is set for component with \
                         focusKey: {parent_focus_key}. Default coordinate-based navigation requires fresh layout \
                         data and may behave incorrectly."
                    );
                }
                let sorted_siblings = siblings_in_direction(
                    siblings,
                    |(_, layout)| layout,
                    &layout,
                    direction,
                    writing_direction,
                    method,
                    custom.as_ref(),
                );
                if debug {
                    let keys: Vec<&str> = sorted_siblings.iter().map(|(key, _)| key.as_str()).collect();
                    self.log(
                        "smartNavigate",
                        &format!("siblings {} elements: {}", keys.len(), keys.join(", ")),
                    );
                }
                sorted_siblings.into_iter().next().map(|(focus_key, _)| focus_key)
            };

            self.log("smartNavigate", &format!("nextComponent {next_focus_key:?}"));

            if let Some(next_focus_key) = next_focus_key {
                self.set_immediate_focus(next_focus_key, focus_details);
                return;
            }

            let stop = {
                let state = self.state.borrow();
                match state.focusable_components.get(&parent_focus_key) {
                    // Nothing to go up to: the next round finds no component and ends.
                    None => false,
                    Some(parent) => {
                        parent.is_focus_boundary
                            && match &parent.focus_boundary_directions {
                                Some(directions) => directions.contains(&direction),
                                None => true,
                            }
                    }
                }
            };
            if stop {
                return;
            }
            if parent_focus_key.is_empty() {
                // PORT-NOTE: an empty parent key made the original start over from the focused component and
                // never end (`'' || this.focusKey`). It ends here.
                return;
            }
            from_parent_focus_key = Some(parent_focus_key);
        }
    }

    fn save_last_focused_child_key(&self, parent_focus_key: &str, focus_key: &str) {
        let mut state = self.state.borrow_mut();
        if let Some(component) = state.focusable_components.get_mut(parent_focus_key) {
            component.last_focused_child_key = Some(focus_key.to_string());
        }
        self.log_state(
            &state,
            "saveLastFocusedChildKey",
            &format!("{parent_focus_key} lastFocusedChildKey set {focus_key}"),
        );
    }

    fn log_state(&self, state: &State, function_name: &str, debug_string: &str) {
        if state.debug {
            tracing::debug!(target: "playout:spatial", "{function_name} {debug_string}");
        }
    }

    fn log(&self, function_name: &str, debug_string: &str) {
        let debug = self.state.try_borrow().map(|state| state.debug).unwrap_or(false);
        if debug {
            tracing::debug!(target: "playout:spatial", "{function_name} {debug_string}");
        }
    }

    /// Returns the current focus key: the key last focused, even when its component is gone since.
    pub fn get_current_focus_key(&self) -> Option<String> {
        self.state.borrow().focus_key.clone()
    }

    /// Returns the focus key to which focus can be forced if there are force-focusable components. A component
    /// closest to the top left viewport corner (0,0) is returned.
    pub fn get_forced_focus_key(&self) -> Option<String> {
        let (force_focusable_components, method, custom) = {
            let state = self.state.borrow();
            let components: Vec<(String, FocusableComponentLayout)> = state
                .focusable_components
                .values()
                .filter(|component| component.focusable && component.force_focus)
                .map(|component| (component.focus_key.clone(), component.layout.clone()))
                .collect();
            (
                components,
                state.distance_calculation_method,
                state.custom_distance_calculation_function.clone(),
            )
        };
        // Searching of the top level component that is closest to the top left viewport corner (0,0). To achieve
        // meaningful and coherent results, 'down' direction is forced.
        let sorted_force_focusable_components = sort_siblings_by_priority(
            force_focusable_components,
            |(_, layout)| layout,
            &FocusableComponentLayout::default(),
            Direction::Down,
            method,
            custom.as_ref(),
        );
        sorted_force_focusable_components
            .into_iter()
            .next()
            .map(|(focus_key, _)| focus_key)
    }

    /// This function tries to determine the next component to Focus. It's either the target node OR the one down
    /// by the Tree if node has children components. Based on "targetFocusKey" which means the "intended component
    /// to focus".
    async fn get_next_focus_key(self: &Rc<Self>, target_focus_key: String) -> String {
        let mut target_focus_key = target_focus_key;
        // Each round is one level down (the original recursed). Two components that name each other as last focused would
        // never end: no tree is deeper than the registry.
        let mut steps = self.state.borrow().focusable_components.len() + 1;
        loop {
            if steps == 0 {
                return target_focus_key;
            }
            steps -= 1;
            enum Next {
                Done,
                Go(String),
                Measure(Vec<Snapshot>),
            }
            let next = {
                let state = self.state.borrow();
                // Security check, if component doesn't exist, stay on the same focusKey
                match state.focusable_components.get(&target_focus_key) {
                    None => Next::Done,
                    Some(target_component) => {
                        let children: Vec<Snapshot> = state
                            .focusable_components
                            .values()
                            .filter(|component| {
                                component.parent_focus_key == target_focus_key && component.focusable
                            })
                            .map(FocusableComponent::snapshot)
                            .collect();
                        if children.is_empty() {
                            // If no children, just return targetFocusKey back
                            self.log_state(
                                &state,
                                "getNextFocusKey",
                                &format!("targetFocusKey {target_focus_key}"),
                            );
                            Next::Done
                        } else {
                            let last_focused_child_key = truthy(&target_component.last_focused_child_key);
                            let preferred_child_focus_key = truthy(&target_component.preferred_child_focus_key);
                            self.log_state(
                                &state,
                                "getNextFocusKey",
                                &format!("lastFocusedChildKey is {last_focused_child_key:?}"),
                            );
                            self.log_state(
                                &state,
                                "getNextFocusKey",
                                &format!("preferredChildFocusKey is {preferred_child_focus_key:?}"),
                            );
                            let participating = |key: &String| {
                                state
                                    .focusable_components
                                    .get(key)
                                    .is_some_and(|component| component.focusable)
                            };
                            match (last_focused_child_key, preferred_child_focus_key) {
                                // First of all trying to focus last focused child
                                (Some(last), _)
                                    if target_component.save_last_focused_child && participating(last) =>
                                {
                                    Next::Go(last.clone())
                                }
                                // If there is no lastFocusedChild, trying to focus the preferred focused key
                                (_, Some(preferred))
                                    if participating(preferred)
                                        && is_descendant_of(&state, preferred, &target_focus_key) =>
                                {
                                    Next::Go(preferred.clone())
                                }
                                // Otherwise, trying to focus something by coordinates
                                _ => Next::Measure(children),
                            }
                        }
                    }
                }
            };
            match next {
                Next::Done => return target_focus_key,
                Next::Go(key) => target_focus_key = key,
                Next::Measure(children) => {
                    self.update_layouts(
                        children.iter().map(|child| child.focus_key.clone()).collect(),
                        Placing::Children(target_focus_key.clone()),
                    )
                    .await;
                    let state = self.state.borrow();
                    let mut children: Vec<Snapshot> = children
                        .into_iter()
                        .map(|child| match state.focusable_components.get(&child.focus_key) {
                            Some(component) if component.uid == child.uid => component.snapshot(),
                            _ => child,
                        })
                        .collect();
                    // The answer may have changed their order.
                    children.sort_by_key(|child| {
                        state
                            .focusable_components
                            .get_index_of(&child.focus_key)
                            .unwrap_or(usize::MAX)
                    });
                    let closest = get_child_closest_to_origin(
                        children,
                        |child| &child.layout,
                        state.writing_direction,
                        state.window_inner_width,
                    );
                    match closest {
                        Some(child) => {
                            self.log_state(
                                &state,
                                "getNextFocusKey",
                                &format!("childKey will be focused {}", child.focus_key),
                            );
                            target_focus_key = child.focus_key;
                        }
                        None => return target_focus_key,
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // The registry
    // -----------------------------------------------------------------------------------------------------------

    /// `addFocusable(payload)`: register a component. `use_focusable` does it when the component mounts.
    pub fn add_focusable(self: &Rc<Self>, payload: AddFocusablePayload) {
        let focus_key = payload.focus_key.clone();
        let preferred_child_focus_key = payload.preferred_child_focus_key.clone();
        let has_node = payload.node.is_some();
        let (uid, replaced) = {
            let mut state = self.state.borrow_mut();
            state.next_uid += 1;
            let uid = state.next_uid;
            let order = match payload.order {
                Some(order) => order,
                None => {
                    state.next_order += 1;
                    state.next_order
                }
            };
            let component = FocusableComponent {
                uid,
                rank: component_rank(&payload.focus_key, order),
                placed: false,
                focus_key: payload.focus_key,
                node: payload.node,
                parent_focus_key: payload.parent_focus_key,
                on_enter_press: payload.on_enter_press,
                on_enter_release: payload.on_enter_release,
                on_arrow_press: payload.on_arrow_press,
                on_arrow_release: payload.on_arrow_release,
                on_focus: payload.on_focus,
                on_blur: payload.on_blur,
                on_update_focus: payload.on_update_focus,
                on_update_has_focused_child: payload.on_update_has_focused_child,
                next_focus_resolver: payload.next_focus_resolver,
                measure_children_layout: payload.measure_children_layout,
                save_last_focused_child: payload.save_last_focused_child,
                track_children: payload.track_children,
                preferred_child_focus_key: payload.preferred_child_focus_key,
                focusable: payload.focusable,
                is_focus_boundary: payload.is_focus_boundary,
                focus_boundary_directions: payload.focus_boundary_directions,
                auto_restore_focus: payload.auto_restore_focus,
                force_focus: payload.force_focus,
                accessibility_label: payload.accessibility_label,
                last_focused_child_key: None,
                layout_updated_at: 0,
                layout: FocusableComponentLayout {
                    // Node ref is also duplicated in layout to be reported in onFocus callback
                    node: payload.node,
                    ..FocusableComponentLayout::default()
                },
            };
            let replaced = match state.focusable_components.get_mut(&focus_key) {
                // The key is taken: as assigning an existing property did, the new record takes its place.
                Some(existing) => {
                    let rank = existing.rank;
                    Some(std::mem::replace(existing, FocusableComponent { rank, ..component }))
                }
                None => {
                    let index = state
                        .focusable_components
                        .values()
                        .position(|other| other.rank > component.rank)
                        .unwrap_or(state.focusable_components.len());
                    state
                        .focusable_components
                        .shift_insert(index, focus_key.clone(), component);
                    None
                }
            };
            (uid, replaced)
        };
        drop(replaced);

        if !has_node {
            tracing::warn!(
                "Component added without a node reference. This will result in its coordinates being empty and \
                 may cause lost focus. Check the \"ref\" passed to \"useFocusable\": {focus_key}"
            );
        }

        self.queue_layout_update(&focus_key, uid);
        self.log("addFocusable", &format!("Component added: {focus_key}"));

        // If for some reason this component was already focused before it was added, call the update. Gated
        // behind the focusOnPresetKey option (enabled by default) so this implicit refocus can be opted out of.
        let preset = {
            let state = self.state.borrow();
            state.focus_on_preset_key && state.focus_key.as_deref() == Some(focus_key.as_str())
        };
        if preset {
            let target = truthy(&preferred_child_focus_key)
                .cloned()
                .unwrap_or_else(|| focus_key.clone());
            self.set_immediate_focus(target, FocusDetails::default());
        }

        // Parent nodes are created after children, and child may focus itself. If so, it's required to check if
        // parent lies on a path to focused child.
        let focused_below = {
            let state = self.state.borrow();
            let mut current = state
                .focus_key
                .as_ref()
                .and_then(|key| state.focusable_components.get(key));
            let mut found = false;
            // A parent chain that loops would never end: no chain is longer than the registry.
            let mut steps = state.focusable_components.len() + 1;
            while let Some(component) = current {
                if component.parent_focus_key == focus_key {
                    found = true;
                    break;
                }
                if steps == 0 {
                    break;
                }
                steps -= 1;
                current = state.focusable_components.get(&component.parent_focus_key);
            }
            if found {
                state.focus_key.clone()
            } else {
                None
            }
        };
        if let Some(focused) = focused_below {
            self.update_parents_has_focused_child(&focused, &FocusDetails::default());
            self.update_parents_last_focused_child(&focused);
        }
    }

    /// `removeFocusable({ focusKey })`: forget a component. `use_focusable` does it when the component unmounts.
    pub fn remove_focusable(self: &Rc<Self>, focus_key: &str) {
        let Some(on_update_focus) = self
            .state
            .borrow()
            .focusable_components
            .get(focus_key)
            .map(|component| component.on_update_focus.clone())
        else {
            return;
        };
        on_update_focus(false);
        self.log("removeFocusable", &format!("Component removed: {focus_key}"));

        let (removed, restore_to) = {
            let mut state = self.state.borrow_mut();
            let removed = state.focusable_components.shift_remove(focus_key);
            let Some(parent_focus_key) = removed.as_ref().map(|component| component.parent_focus_key.clone())
            else {
                return;
            };

            let had_focused_child = state.parents_having_focused_child.iter().any(|key| key == focus_key);
            state.parents_having_focused_child.retain(|key| key != focus_key);

            let is_focused = state.focus_key.as_deref() == Some(focus_key);
            let mut restore_to = None;
            if let Some(parent_component) = state.focusable_components.get_mut(&parent_focus_key) {
                // If the component was stored as lastFocusedChild, clear lastFocusedChildKey from parent
                if parent_component.last_focused_child_key.as_deref() == Some(focus_key) {
                    parent_component.last_focused_child_key = None;
                }
                // If the component was also focused at this time, OR had focused child, focus its parent -> it
                // will focus another child. Normally the order of components unmount is children -> parents, but
                // sometimes parent can be removed before the child. So we need to check not only for the current
                // Leaf component focus state, but also if it was a Parent that had focused child.
                if (is_focused || had_focused_child) && parent_component.auto_restore_focus {
                    restore_to = Some(parent_focus_key);
                }
            }
            (removed, restore_to)
        };
        // The handlers of the removed component are dropped outside the borrow.
        drop(removed);

        if let Some(parent_focus_key) = restore_to {
            self.log(
                "removeFocusable",
                &format!("Component removed: {focus_key}. Auto restoring focus to: {parent_focus_key}"),
            );
            // Focusing parent with a slight delay. This is to avoid multiple focus restorations if multiple
            // children getting unmounted in one render cycle.
            self.set_focus_debounced(parent_focus_key);
        }
    }

    /// `setFocusDebounced(focusKey)`: lodash `debounce(setFocus, AUTO_RESTORE_FOCUS_DELAY)`, trailing edge only.
    fn set_focus_debounced(self: &Rc<Self>, focus_key: String) {
        if !rt::has_runtime() {
            // No window, no timers (a plain unit test): nothing restores the focus.
            return;
        }
        let previous = self.state.borrow_mut().restore_focus_timer.take();
        rt::clear_timeout(previous);
        let weak = Rc::downgrade(self);
        let timer = rt::set_timeout(AUTO_RESTORE_FOCUS_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            this.state.borrow_mut().restore_focus_timer = None;
            this.set_focus(&focus_key, FocusDetails::default());
        });
        self.state.borrow_mut().restore_focus_timer = Some(timer);
    }

    fn cancel_set_focus_debounced(&self) {
        let timer = self.state.borrow_mut().restore_focus_timer.take();
        if timer.is_some() {
            rt::clear_timeout(timer);
        }
    }

    /// The first measurement of a component that was just added. PORT-NOTE: the original measured each one as it
    /// was added; a screen adds hundreds in one pass and each measurement is a message to the page, so they are
    /// collected and measured together right after.
    fn queue_layout_update(self: &Rc<Self>, focus_key: &str, uid: u64) {
        let start = {
            let mut state = self.state.borrow_mut();
            state.layout_queue.push((focus_key.to_string(), uid));
            !std::mem::replace(&mut state.layout_flush_scheduled, true)
        };
        if !start {
            return;
        }
        let this = self.clone();
        self.start(async move {
            hop().await;
            let queued = {
                let mut state = this.state.borrow_mut();
                state.layout_flush_scheduled = false;
                let queued = std::mem::take(&mut state.layout_queue);
                // Only what is still the same registration.
                queued
                    .into_iter()
                    .filter(|(focus_key, uid)| {
                        state
                            .focusable_components
                            .get(focus_key)
                            .is_some_and(|component| component.uid == *uid)
                    })
                    .map(|(focus_key, _)| focus_key)
                    .collect::<Vec<_>>()
            };
            this.update_layouts(queued, Placing::All).await;
        });
    }

    /// `getNodeLayoutByFocusKey(focusKey).then(handler)`: deliver an `onFocus` / `onBlur` once the layout of its
    /// component is measured. Deliveries keep their order.
    fn notify(self: &Rc<Self>, kind: NotifyKind, focus_key: &str, uid: Option<u64>, details: &FocusDetails) {
        let start = {
            let mut state = self.state.borrow_mut();
            state.notifications.push_back(Notification {
                kind,
                focus_key: focus_key.to_string(),
                uid,
                details: details.clone(),
            });
            !std::mem::replace(&mut state.notifying, true)
        };
        if !start {
            return;
        }
        let this = self.clone();
        self.start(async move {
            // The handlers ran a few microtasks after the focus change: never inside it.
            hop().await;
            loop {
                let batch: Vec<Notification> = {
                    let mut state = this.state.borrow_mut();
                    if state.notifications.is_empty() {
                        state.notifying = false;
                        return;
                    }
                    state.notifications.drain(..).collect()
                };
                let mut focus_keys: Vec<String> = Vec::new();
                for notification in &batch {
                    if !focus_keys.contains(&notification.focus_key) {
                        focus_keys.push(notification.focus_key.clone());
                    }
                }
                this.update_layouts(focus_keys, Placing::None).await;
                for notification in batch {
                    // PORT-NOTE: the original called the handler of the record it held even when the component
                    // had been removed meanwhile (with a null layout). A removed component's handlers belong to
                    // a component that no longer exists here (its signals are gone), so that call is left out.
                    let delivery = {
                        let state = this.state.borrow();
                        state
                            .focusable_components
                            .get(&notification.focus_key)
                            .filter(|component| notification.uid.is_none_or(|uid| uid == component.uid))
                            .map(|component| {
                                let handler = match notification.kind {
                                    NotifyKind::Focus => component.on_focus.clone(),
                                    NotifyKind::Blur => component.on_blur.clone(),
                                };
                                (handler, component.layout.clone())
                            })
                    };
                    if let Some((handler, layout)) = delivery {
                        handler(layout, notification.details);
                        this.log(
                            "setCurrentFocusedKey",
                            &format!("{:?} {}", notification.kind, notification.focus_key),
                        );
                    }
                }
            }
        });
    }

    fn set_current_focused_key(self: &Rc<Self>, new_focus_key: &str, focus_details: &FocusDetails) {
        let old_component = {
            let state = self.state.borrow();
            state
                .focus_key
                .as_ref()
                .filter(|focus_key| focus_key.as_str() != new_focus_key)
                .and_then(|focus_key| state.focusable_components.get(focus_key))
                .map(|component| {
                    (
                        component.focus_key.clone(),
                        component.uid,
                        component.node,
                        component.on_update_focus.clone(),
                    )
                })
        };
        if let Some((old_focus_key, uid, node, on_update_focus)) = old_component {
            on_update_focus(false);
            let options = self.options();
            self.adapter().blur_node(node, options);
            self.notify(NotifyKind::Blur, &old_focus_key, Some(uid), focus_details);
        }

        self.state.borrow_mut().focus_key = Some(new_focus_key.to_string());

        let new_component = self
            .state
            .borrow()
            .focusable_components
            .get(new_focus_key)
            .map(|component| (component.uid, component.node, component.on_update_focus.clone()));
        if let Some((uid, node, on_update_focus)) = new_component {
            let options = self.options();
            self.adapter().focus_node(node, options);
            on_update_focus(true);
            self.notify(NotifyKind::Focus, new_focus_key, Some(uid), focus_details);
        }
    }

    /// The focus keys of the registered ancestors of `focus_key`, nearest first.
    fn parents_of(state: &State, focus_key: &str) -> Vec<String> {
        let mut parents = Vec::new();
        let mut current_component = state.focusable_components.get(focus_key);
        // Recursively iterate the tree up and find all the parents' focus keys. (A chain that loops would never
        // end: no chain is longer than the registry.)
        while let Some(component) = current_component {
            let parent_component = state.focusable_components.get(&component.parent_focus_key);
            if let Some(parent) = parent_component {
                if parents.len() > state.focusable_components.len() {
                    break;
                }
                parents.push(parent.focus_key.clone());
            }
            current_component = parent_component;
        }
        parents
    }

    fn update_parents_has_focused_child(self: &Rc<Self>, focus_key: &str, focus_details: &FocusDetails) {
        let (parents, parents_to_remove_flag, parents_to_add_flag) = {
            let state = self.state.borrow();
            let parents = Self::parents_of(&state, focus_key);
            let remove = difference(&state.parents_having_focused_child, &parents);
            let add = difference(&parents, &state.parents_having_focused_child);
            (parents, remove, add)
        };

        for parent_focus_key in &parents_to_remove_flag {
            self.update_has_focused_child(parent_focus_key, false);
            self.on_intermediate_node_became_blurred(parent_focus_key, focus_details);
        }
        for parent_focus_key in &parents_to_add_flag {
            self.update_has_focused_child(parent_focus_key, true);
            self.on_intermediate_node_became_focused(parent_focus_key, focus_details);
        }

        self.state.borrow_mut().parents_having_focused_child = parents;
    }

    fn update_has_focused_child(&self, parent_focus_key: &str, has_focused_child: bool) {
        let handler = {
            let state = self.state.borrow();
            state
                .focusable_components
                .get(parent_focus_key)
                .filter(|parent| parent.track_children)
                .map(|parent| parent.on_update_has_focused_child.clone())
        };
        if let Some(handler) = handler {
            handler(has_focused_child);
        }
    }

    fn update_parents_last_focused_child(&self, focus_key: &str) {
        // Recursively iterate the tree up and update all the parent's lastFocusedChild
        let chain: Vec<(String, String)> = {
            let state = self.state.borrow();
            let mut chain = Vec::new();
            let mut current_component = state.focusable_components.get(focus_key);
            while let Some(component) = current_component {
                let parent_component = state.focusable_components.get(&component.parent_focus_key);
                if let Some(parent) = parent_component {
                    if chain.len() > state.focusable_components.len() {
                        break;
                    }
                    chain.push((parent.focus_key.clone(), component.focus_key.clone()));
                }
                current_component = parent_component;
            }
            chain
        };
        for (parent_focus_key, child_focus_key) in chain {
            self.save_last_focused_child_key(&parent_focus_key, &child_focus_key);
        }
    }

    /// `getKeyMap()`.
    pub fn get_key_map(&self) -> KeyMap {
        self.state.borrow().key_map.clone()
    }

    /// `setKeyMap(keyMap)`: the codes the engine's own key listener reacts to.
    pub fn set_key_map(&self, key_map: KeyMap) {
        self.state.borrow_mut().key_map = key_map;
    }

    /// Whether a component is registered under `focus_key`.
    pub fn is_focusable_component(&self, focus_key: &str) -> bool {
        self.state.borrow().focusable_components.contains_key(focus_key)
    }

    /// Checks whether the focusableComponent is actually participating in spatial navigation (in other words, is
    /// a 'focusable' focusableComponent). Seems less confusing than calling it isFocusableFocusableComponent().
    pub fn is_participating_focusable_component(&self, focus_key: &str) -> bool {
        self.state
            .borrow()
            .focusable_components
            .get(focus_key)
            .is_some_and(|component| component.focusable)
    }

    /// Checks whether the focusableComponent is a descendant of another component: `ancestor_focus_key` is the
    /// parent focus key of the component or of one of its registered ancestors.
    pub fn is_descendant_of(&self, focus_key: &str, ancestor_focus_key: &str) -> bool {
        is_descendant_of(&self.state.borrow(), focus_key, ancestor_focus_key)
    }

    fn on_intermediate_node_became_focused(self: &Rc<Self>, focus_key: &str, focus_details: &FocusDetails) {
        if self.is_participating_focusable_component(focus_key) {
            self.notify(NotifyKind::Focus, focus_key, None, focus_details);
        }
    }

    fn on_intermediate_node_became_blurred(self: &Rc<Self>, focus_key: &str, focus_details: &FocusDetails) {
        if self.is_participating_focusable_component(focus_key) {
            self.notify(NotifyKind::Blur, focus_key, None, focus_details);
        }
    }

    /// `pause()`: the engine's own key listener and `navigate_by_direction` do nothing until [`Self::resume`].
    pub fn pause(&self) {
        self.state.borrow_mut().paused = true;
    }

    /// `resume()`.
    pub fn resume(&self) {
        self.state.borrow_mut().paused = false;
    }

    /// Builds and utters accessibility labels when focus changes. Parent region labels are spoken only when
    /// entering a new region (similar to aria-label on role=region). When navigating within the same parent, only
    /// the leaf node's label is spoken.
    ///
    /// Must be called BEFORE updateParentsHasFocusedChild so we can compare the new parent chain against the
    /// current one to detect newly entered regions.
    fn utter_accessibility_labels(&self, new_focus_key: &str) {
        let (on_utter_text, labels) = {
            let state = self.state.borrow();
            let Some(on_utter_text) = state.on_utter_text.clone() else {
                return;
            };
            // Don't utter if focus hasn't actually changed
            if state.focus_key.as_deref() == Some(new_focus_key) {
                return;
            }
            let Some(new_component) = state.focusable_components.get(new_focus_key) else {
                return;
            };
            // Walk up the tree to collect all parents of the new focus key (bottom-up)
            let parent_chain = Self::parents_of(&state, new_focus_key);
            // Find newly entered parent regions (parents not in the current focused parent chain). These are
            // regions whose labels should be spoken because focus is entering them for the first time.
            let mut newly_entered_parents = difference(&parent_chain, &state.parents_having_focused_child);
            // Reverse to get top-down order (root -> leaf) for natural reading order
            newly_entered_parents.reverse();
            // Collect labels from newly entered parent regions and the leaf node
            let mut labels: Vec<String> = newly_entered_parents
                .iter()
                .filter_map(|parent_key| state.focusable_components.get(parent_key))
                .filter_map(|parent| truthy(&parent.accessibility_label).cloned())
                .collect();
            if let Some(label) = truthy(&new_component.accessibility_label) {
                labels.push(label.clone());
            }
            (on_utter_text, labels)
        };
        if !labels.is_empty() {
            on_utter_text(labels.join(", "));
        }
    }

    /// `setFocus(focusKey, focusDetails)`: give the focus to a component, or, for a container, to the child it
    /// resolves to (last focused, preferred, nearest the origin). An empty key or [`ROOT_FOCUS_KEY`] focuses the
    /// force-focusable component nearest the top left. Returns at once; the change follows (see
    /// [`SpatialNavigationService::idle`]).
    pub fn set_focus(self: &Rc<Self>, focus_key: &str, focus_details: FocusDetails) {
        // Cancel any pending auto-restore focus calls if we are setting focus manually. (The first statement of
        // the original's setFocus, which ran at the call unless a key event was being handled.)
        if !self.scheduler.has_current_task() {
            self.cancel_set_focus_debounced();
        }
        let focus_key = focus_key.to_string();
        self.when_mounted(Box::new(move |service| {
            let this = service.clone();
            service.schedule_priority(Box::new(move || {
                Box::pin(async move { this.set_focus_now(focus_key, focus_details).await })
            }));
        }));
    }

    /// `setImmediateFocus`: `setFocus` that does not queue behind a key event.
    fn set_immediate_focus(self: &Rc<Self>, focus_key: String, focus_details: FocusDetails) {
        self.when_mounted(Box::new(move |service| {
            let this = service.clone();
            service.start(async move { this.set_focus_now(focus_key, focus_details).await });
        }));
    }

    async fn set_focus_now(self: &Rc<Self>, focus_key: String, focus_details: FocusDetails) {
        // Cancel any pending auto-restore focus calls if we are setting focus manually
        self.cancel_set_focus_debounced();

        if !self.state.borrow().enabled {
            return;
        }

        self.log("setFocus", &format!("focusKey {focus_key}"));

        // When focusKey is not provided or is equal to `ROOT_FOCUS_KEY`, an attempt is made, to force focus one of
        // the Focusable Containers, that have "forceFocus" flag enabled. A component closest to the top left
        // viewport corner (0,0) is force-focused.
        let focus_key = if focus_key.is_empty() || focus_key == ROOT_FOCUS_KEY {
            self.measure_new_forced_components().await;
            match self.get_forced_focus_key() {
                Some(forced_key) => forced_key,
                // If there is no force-focusable key either then we abort
                None => {
                    self.log("setFocus", "Aborted due to missing force-focusable key");
                    return;
                }
            }
        } else {
            focus_key
        };

        let new_focus_key = self.get_next_focus_key(focus_key).await;
        // `await`: the change is never made inside the call that asked for it.
        hop().await;

        if new_focus_key.is_empty() {
            self.log("setFocus", "Aborted due to missing next focus key");
            return;
        }

        self.log("setFocus", &format!("newFocusKey {new_focus_key}"));

        // Utter accessibility labels BEFORE updating parents so we can detect newly entered regions
        self.utter_accessibility_labels(&new_focus_key);

        self.set_current_focused_key(&new_focus_key, &focus_details);
        self.update_parents_has_focused_child(&new_focus_key, &focus_details);
        self.update_parents_last_focused_child(&new_focus_key);
    }

    /// `updateAllLayouts()`: measure every component again (after the page was laid out differently).
    pub fn update_all_layouts(self: &Rc<Self>) {
        self.when_mounted(Box::new(move |service| {
            let this = service.clone();
            service.schedule_priority(Box::new(move || {
                Box::pin(async move {
                    let focus_keys: Vec<String> = {
                        let state = this.state.borrow();
                        if !state.enabled {
                            return;
                        }
                        state
                            .focusable_components
                            .values()
                            .filter(|component| {
                                state
                                    .focusable_components
                                    .get(&component.parent_focus_key)
                                    .is_none_or(|parent| parent.measure_children_layout)
                            })
                            .map(|component| component.focus_key.clone())
                            .collect()
                    };
                    this.update_layouts(focus_keys, Placing::All).await;
                })
            }));
        }));
    }

    /// `updateLayout(focusKey)` for several components: measure them and keep the layouts, and put the components of
    /// `placing` in document order.
    async fn update_layouts(self: &Rc<Self>, focus_keys: Vec<String>, placing: Placing) {
        let (adapter, targets, uids, placed, placed_nodes) = {
            let state = self.state.borrow();
            let mut targets = Vec::new();
            let mut uids = Vec::new();
            for focus_key in &focus_keys {
                if let Some(component) = state.focusable_components.get(focus_key) {
                    targets.push(MeasureTarget {
                        focus_key: component.focus_key.clone(),
                        node: component.node,
                    });
                    uids.push(component.uid);
                }
            }
            let mut placed = Vec::new();
            let mut placed_nodes = Vec::new();
            for component in state.focusable_components.values() {
                let ask = match &placing {
                    Placing::None => false,
                    Placing::Children(parent_focus_key) => component.parent_focus_key == *parent_focus_key,
                    Placing::All => true,
                };
                if ask {
                    placed.push((component.focus_key.clone(), component.uid));
                    placed_nodes.push(component.node);
                }
            }
            (state.layout_adapter.clone(), targets, uids, placed, placed_nodes)
        };
        if targets.is_empty() {
            return;
        }
        let measuring = adapter.measure_layouts(targets.clone());
        let (measured, places) = if placed_nodes.len() > 1 {
            // Both questions go to the page together: one wait.
            futures::future::join(measuring, adapter.document_order(placed_nodes)).await
        } else {
            (measuring.await, Vec::new())
        };
        let now = rt::date_now();
        let mut state = self.state.borrow_mut();
        state.put_in_document_order(placed, places);
        if let Some(window_inner_width) = measured.window_inner_width {
            state.window_inner_width = window_inner_width;
        }
        let mut layouts = measured.layouts.into_iter();
        for (target, uid) in targets.into_iter().zip(uids) {
            let layout = layouts.next().unwrap_or_default();
            if let Some(component) = state.focusable_components.get_mut(&target.focus_key) {
                // A component that was removed (or replaced) while it was measured keeps nothing.
                if component.uid == uid {
                    component.layout = FocusableComponentLayout {
                        node: component.node,
                        ..layout
                    };
                    component.layout_updated_at = now;
                }
            }
        }
    }

    /// `updateFocusable(focusKey, payload)`: what a re-render changed about a registered component.
    pub fn update_focusable(&self, focus_key: &str, payload: UpdateFocusablePayload) {
        let old = {
            let mut state = self.state.borrow_mut();
            let Some(component) = state.focusable_components.get_mut(focus_key) else {
                return;
            };
            // PORT-NOTE: the original left `onArrowRelease` out here (the hook passed it, the service dropped it),
            // so a component kept the arrow-release handler of its first render. Here it is updated with the
            // others: handlers are always those of the latest render.
            let old = (
                std::mem::replace(&mut component.on_enter_press, payload.on_enter_press),
                std::mem::replace(&mut component.on_enter_release, payload.on_enter_release),
                std::mem::replace(&mut component.on_arrow_press, payload.on_arrow_press),
                std::mem::replace(&mut component.on_arrow_release, payload.on_arrow_release),
                std::mem::replace(&mut component.on_focus, payload.on_focus),
                std::mem::replace(&mut component.on_blur, payload.on_blur),
                std::mem::replace(&mut component.next_focus_resolver, payload.next_focus_resolver),
            );
            component.preferred_child_focus_key = payload.preferred_child_focus_key;
            component.focusable = payload.focusable;
            component.is_focus_boundary = payload.is_focus_boundary;
            component.focus_boundary_directions = payload.focus_boundary_directions;
            component.accessibility_label = payload.accessibility_label;
            component.measure_children_layout = payload.measure_children_layout;
            // Reset layout updated at to force a layout update
            component.layout_updated_at = 0;
            if let Some(node) = payload.node {
                component.node = Some(node);
            }
            old
        };
        // The replaced handlers are dropped outside the borrow.
        drop(old);
    }

    /// Whether a component is registered under `focus_key`.
    pub fn does_focusable_exist(&self, focus_key: &str) -> bool {
        self.is_focusable_component(focus_key)
    }

    /// Makes a container forget its last focused child, so the next time focus enters it, it goes to
    /// `preferred_child_focus_key` (or the first child) instead. Does not move focus.
    pub fn clear_last_focused_child(&self, focus_key: &str) {
        if let Some(component) = self.state.borrow_mut().focusable_components.get_mut(focus_key) {
            component.last_focused_child_key = None;
        }
    }

    /// This function updates the writing direction: `rtl` whether the writing direction is right-to-left.
    pub fn update_rtl(&self, rtl: bool) {
        self.state.borrow_mut().writing_direction = if rtl {
            WritingDirection::Rtl
        } else {
            WritingDirection::Ltr
        };
    }

    /// The layout a component had when it was last measured.
    pub fn get_layout(&self, focus_key: &str) -> Option<FocusableComponentLayout> {
        self.state
            .borrow()
            .focusable_components
            .get(focus_key)
            .map(|component| component.layout.clone())
    }

    /// The focus keys of the registered components, in the order the engine considers them.
    pub fn focus_keys(&self) -> Vec<String> {
        self.state.borrow().focusable_components.keys().cloned().collect()
    }
}

fn is_descendant_of(state: &State, focus_key: &str, ancestor_focus_key: &str) -> bool {
    let mut current_component = state.focusable_components.get(focus_key);
    // A parent chain that loops would never end: no chain is longer than the registry.
    let mut steps = state.focusable_components.len() + 1;
    while let Some(component) = current_component {
        if component.parent_focus_key == ancestor_focus_key {
            return true;
        }
        if steps == 0 {
            return false;
        }
        steps -= 1;
        current_component = state.focusable_components.get(&component.parent_focus_key);
    }
    false
}
