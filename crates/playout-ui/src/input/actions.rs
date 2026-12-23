//! The action bus. Gamepad buttons, keyboard keys and pointer buttons are translated into abstract actions;
//! [`dispatch_action`] routes directions to the focus engine, 'accept' to the focused element and every other action
//! to the handlers of the topmost layer. A layer is pushed by each modal (`use_focus_layer`) so a screen underneath a
//! modal never receives its back/x/y presses.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::focus::{self, FocusDetails};
use crate::react::Unsubscribe;
use crate::window_local::WindowLocal;

/// Re-exported from the focus engine so actions and focus share one `Direction` type.
pub use super::focus::Direction;

/// A string-literal union: an enum that serializes as the original strings, with `as_str()` and `FromStr`.
macro_rules! string_union {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            /// The original string.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok($name::$variant),)+
                    other => Err(anyhow::anyhow!(concat!("unknown ", stringify!($name), ": {}"), other)),
                }
            }
        }
    };
}

string_union! {
    /// 'section-prev' / 'section-next' come from the gamepad's D-pad up / down only (not the left stick or the
    /// keyboard arrows) and are offered to the handlers first: the library grid jumps to the previous / next section.
    /// When no handler takes one, the press goes on as the plain direction. 'rs-up' / 'rs-down' are the right stick's
    /// up / down.
    Action {
        Up => "up",
        Down => "down",
        Left => "left",
        Right => "right",
        Accept => "accept",
        Back => "back",
        X => "x",
        Y => "y",
        Lb => "lb",
        Rb => "rb",
        Start => "start",
        Select => "select",
        Lt => "lt",
        Rt => "rt",
        SectionPrev => "section-prev",
        SectionNext => "section-next",
        RsUp => "rs-up",
        RsDown => "rs-down",
    }
}

string_union! {
    /// Actions that go to the handler stack (everything that is not a direction or accept).
    ButtonAction {
        Back => "back",
        X => "x",
        Y => "y",
        Lb => "lb",
        Rb => "rb",
        Start => "start",
        Select => "select",
        Lt => "lt",
        Rt => "rt",
        SectionPrev => "section-prev",
        SectionNext => "section-next",
        RsUp => "rs-up",
        RsDown => "rs-down",
    }
}

string_union! {
    /// Where an action came from.
    ActionSource {
        Gamepad => "gamepad",
        Keyboard => "keyboard",
        Mouse => "mouse",
        Touch => "touch",
        Program => "program",
    }
}

/// What an [`Action`] is, for routing: the narrowing the original got from its union types.
enum Route {
    Direction(Direction),
    Accept,
    Button(ButtonAction),
}

impl Action {
    fn route(self) -> Route {
        match self {
            Action::Up => Route::Direction(Direction::Up),
            Action::Down => Route::Direction(Direction::Down),
            Action::Left => Route::Direction(Direction::Left),
            Action::Right => Route::Direction(Direction::Right),
            Action::Accept => Route::Accept,
            Action::Back => Route::Button(ButtonAction::Back),
            Action::X => Route::Button(ButtonAction::X),
            Action::Y => Route::Button(ButtonAction::Y),
            Action::Lb => Route::Button(ButtonAction::Lb),
            Action::Rb => Route::Button(ButtonAction::Rb),
            Action::Start => Route::Button(ButtonAction::Start),
            Action::Select => Route::Button(ButtonAction::Select),
            Action::Lt => Route::Button(ButtonAction::Lt),
            Action::Rt => Route::Button(ButtonAction::Rt),
            Action::SectionPrev => Route::Button(ButtonAction::SectionPrev),
            Action::SectionNext => Route::Button(ButtonAction::SectionNext),
            Action::RsUp => Route::Button(ButtonAction::RsUp),
            Action::RsDown => Route::Button(ButtonAction::RsDown),
        }
    }

    /// The direction, when the action is one.
    pub fn direction(self) -> Option<Direction> {
        match self.route() {
            Route::Direction(direction) => Some(direction),
            _ => None,
        }
    }

    /// The button action, when the action goes to the handler stack.
    pub fn button(self) -> Option<ButtonAction> {
        match self.route() {
            Route::Button(button) => Some(button),
            _ => None,
        }
    }
}

impl From<Direction> for Action {
    fn from(direction: Direction) -> Self {
        match direction {
            Direction::Up => Action::Up,
            Direction::Down => Action::Down,
            Direction::Left => Action::Left,
            Direction::Right => Action::Right,
        }
    }
}

impl From<ButtonAction> for Action {
    fn from(button: ButtonAction) -> Self {
        match button {
            ButtonAction::Back => Action::Back,
            ButtonAction::X => Action::X,
            ButtonAction::Y => Action::Y,
            ButtonAction::Lb => Action::Lb,
            ButtonAction::Rb => Action::Rb,
            ButtonAction::Start => Action::Start,
            ButtonAction::Select => Action::Select,
            ButtonAction::Lt => Action::Lt,
            ButtonAction::Rt => Action::Rt,
            ButtonAction::SectionPrev => Action::SectionPrev,
            ButtonAction::SectionNext => Action::SectionNext,
            ButtonAction::RsUp => Action::RsUp,
            ButtonAction::RsDown => Action::RsDown,
        }
    }
}

/// Return false to decline the action so an earlier registration on the same layer gets it; true takes it (a handler
/// of the original that returned nothing took it).
pub type ActionHandler = Rc<dyn Fn(ButtonAction, ActionSource) -> bool>;

/// `Partial<Record<ButtonAction, ActionHandler>>`: collect it from `(ButtonAction, ActionHandler)` pairs.
pub type ActionHandlers = HashMap<ButtonAction, ActionHandler>;

pub const DIRECTIONS: [Direction; 4] = [
    Direction::Up,
    Direction::Down,
    Direction::Left,
    Direction::Right,
];
pub const BUTTON_ACTIONS: [ButtonAction; 13] = [
    ButtonAction::Back,
    ButtonAction::X,
    ButtonAction::Y,
    ButtonAction::Lb,
    ButtonAction::Rb,
    ButtonAction::Start,
    ButtonAction::Select,
    ButtonAction::Lt,
    ButtonAction::Rt,
    ButtonAction::SectionPrev,
    ButtonAction::SectionNext,
    ButtonAction::RsUp,
    ButtonAction::RsDown,
];

/// The implicit bottom layer (the Library view and App-level handlers).
pub const ROOT_LAYER: &str = "root";

/// One [`register_action_handlers`] call; the id is the identity its handlers object had.
struct Registration {
    id: u64,
    handlers: Rc<ActionHandlers>,
}

/// The registrations of one layer, shared so a dispatch keeps reading the live list while handlers change it.
type LayerRegistrations = Rc<RefCell<Vec<Registration>>>;

static LAYERS: WindowLocal<RefCell<Vec<String>>> =
    WindowLocal::new(|| RefCell::new(vec![ROOT_LAYER.to_string()]));
/// Container focus key of each layer (`use_focus_layer` registers it) so a vanished restore target has a fallback.
static LAYER_FOCUS_KEYS: WindowLocal<RefCell<HashMap<String, String>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));
/// Push sequence number of each layer on the stack (the root layer is 0), so a layer can tell a newer one.
static LAYER_ORDERS: WindowLocal<RefCell<HashMap<String, u64>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));
static NEXT_ORDER: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(1));
static REGISTRATIONS: WindowLocal<RefCell<HashMap<String, LayerRegistrations>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));
/// Directions and accept are dropped while set (a modal is playing its exit animation; see [`set_input_frozen`]).
static FROZEN: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// Identities for registrations and listeners (never reset, so an old unregister function finds nothing).
static NEXT_ID: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(1));

fn next_id() -> u64 {
    let id = NEXT_ID.get();
    NEXT_ID.set(id + 1);
    id
}

/// `(action, source, handled)`.
pub type ActionListener = Rc<dyn Fn(Action, ActionSource, bool)>;
static LISTENERS: WindowLocal<RefCell<Vec<(u64, ActionListener)>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));

type LayerListener = Rc<dyn Fn()>;
static LAYER_LISTENERS: WindowLocal<RefCell<Vec<(u64, LayerListener)>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));

/// What [`dispatch_action`] asks of `input/focus.rs`: the seam the tests replace (the original mocked the module).
pub(super) trait FocusCalls {
    fn navigate_by_direction(&self, direction: Direction, details: FocusDetails);
    fn press_arrow(&self, direction: Direction) -> bool;
    fn press_enter(&self);
}

struct EngineCalls;

impl FocusCalls for EngineCalls {
    fn navigate_by_direction(&self, direction: Direction, details: FocusDetails) {
        focus::navigate_by_direction(direction, details);
    }
    fn press_arrow(&self, direction: Direction) -> bool {
        focus::press_arrow(direction)
    }
    fn press_enter(&self) {
        focus::press_enter();
    }
}

pub(super) static FOCUS_CALLS: WindowLocal<RefCell<Rc<dyn FocusCalls>>> =
    WindowLocal::new(|| RefCell::new(Rc::new(EngineCalls) as Rc<dyn FocusCalls>));

pub fn is_direction(action: Action) -> bool {
    action.direction().is_some()
}

/// Make `id` the top layer (moving it up if it is already on the stack). `focus_key` is the focus key of the
/// layer's container (its modal), remembered for [`top_layer_focus_key`].
pub fn push_layer(id: &str, focus_key: Option<&str>) {
    LAYERS.with_mut(|layers| {
        layers.retain(|layer| layer != id);
        layers.push(id.to_string());
    });
    let order = NEXT_ORDER.get();
    NEXT_ORDER.set(order + 1);
    LAYER_ORDERS.with_mut(|orders| orders.insert(id.to_string(), order));
    if let Some(focus_key) = focus_key.filter(|key| !key.is_empty()) {
        LAYER_FOCUS_KEYS.with_mut(|keys| keys.insert(id.to_string(), focus_key.to_string()));
    }
    notify_layers();
}

/// Remove a layer; the root layer can never be removed.
pub fn pop_layer(id: &str) {
    if id == ROOT_LAYER {
        return;
    }
    let removed = LAYERS.with_mut(|layers| {
        let index = layers.iter().position(|layer| layer == id);
        index.map(|index| layers.remove(index)).is_some()
    });
    LAYER_FOCUS_KEYS.with_mut(|keys| keys.remove(id));
    LAYER_ORDERS.with_mut(|orders| orders.remove(id));
    if removed {
        notify_layers();
    }
}

fn notify_layers() {
    // Copied first: a listener may subscribe or unsubscribe while it runs.
    let listeners: Vec<LayerListener> = LAYER_LISTENERS
        .with_ref(|list| list.iter().map(|(_, listener)| listener.clone()).collect());
    for listener in listeners {
        listener();
    }
}

/// Called after every push and pop (the top layer may have changed); returns the unsubscribe function.
pub fn add_layer_listener(listener: impl Fn() + 'static) -> Unsubscribe {
    let id = next_id();
    LAYER_LISTENERS.with_mut(|list| list.push((id, Rc::new(listener))));
    Box::new(move || {
        let _removed = LAYER_LISTENERS.with_mut(|list| take_by_id(list, id));
    })
}

/// Take the entry with this id out (returned, so it is dropped after the list's borrow has ended).
fn take_by_id<T>(list: &mut Vec<(u64, T)>, id: u64) -> Option<(u64, T)> {
    let index = list.iter().position(|(entry, _)| *entry == id)?;
    Some(list.remove(index))
}

/// The layer that currently receives button actions.
pub fn top_layer() -> String {
    LAYERS
        .with_ref(|layers| layers.last().cloned())
        .unwrap_or_else(|| ROOT_LAYER.to_string())
}

/// The container focus key registered for the top layer, or `None` (root layer, or none registered).
pub fn top_layer_focus_key() -> Option<String> {
    let top = top_layer();
    LAYER_FOCUS_KEYS.with_ref(|keys| keys.get(&top).cloned())
}

/// When `id` was pushed, as a number that grows with every push: a layer pushed later has a higher order.
/// 0 for the root layer and for ids that are not on the stack.
pub fn layer_order(id: &str) -> u64 {
    LAYER_ORDERS.with_ref(|orders| orders.get(id).copied().unwrap_or(0))
}

/// Freeze directional and accept input: a modal that is closing keeps its DOM (and its focusables) for the exit
/// animation, and without this a quick B then A would still activate its fading controls. Button actions keep flowing
/// to the top layer, so a second B reaches the layer below as soon as the closing modal has released its layer.
/// ModalHost sets this while any modal is closing.
pub fn set_input_frozen(value: bool) {
    FROZEN.set(value);
}

pub fn is_input_frozen() -> bool {
    FROZEN.get()
}

/// Register handlers on a layer; returns the unregister function. Later registrations are tried first.
pub fn register_action_handlers(layer_id: &str, handlers: ActionHandlers) -> Unsubscribe {
    let id = next_id();
    let list = REGISTRATIONS.with_mut(|all| all.entry(layer_id.to_string()).or_default().clone());
    list.borrow_mut().push(Registration {
        id,
        handlers: Rc::new(handlers),
    });
    let layer_id = layer_id.to_string();
    Box::new(move || {
        let Some(current) = REGISTRATIONS.with_ref(|all| all.get(&layer_id).cloned()) else {
            return;
        };
        let removed = {
            let mut current = current.borrow_mut();
            let index = current.iter().position(|entry| entry.id == id);
            index.map(|index| current.remove(index))
        };
        drop(removed);
        if current.borrow().is_empty() {
            REGISTRATIONS.with_mut(|all| all.remove(&layer_id));
        }
    })
}

/// Observe every dispatched action (debugging, hints); returns the unsubscribe function.
pub fn add_action_listener(listener: impl Fn(Action, ActionSource, bool) + 'static) -> Unsubscribe {
    let id = next_id();
    LISTENERS.with_mut(|list| list.push((id, Rc::new(listener))));
    Box::new(move || {
        let _removed = LISTENERS.with_mut(|list| take_by_id(list, id));
    })
}

fn dispatch_button(action: ButtonAction, source: ActionSource) -> bool {
    let top = top_layer();
    let Some(list) = REGISTRATIONS.with_ref(|all| all.get(&top).cloned()) else {
        return false;
    };
    let count = list.borrow().len();
    for index in (0..count).rev() {
        // Read at each step, not under a borrow while it runs: a handler may register or unregister handlers.
        let handler = list
            .borrow()
            .get(index)
            .and_then(|entry| entry.handlers.get(&action).cloned());
        let Some(handler) = handler else { continue };
        match playout_shared::panics::catch_panic(|| handler(action, source)) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => {
                // The panic hook has already reported the message.
                tracing::error!("[playout:actions] handler for '{action}' panicked");
                return true;
            }
        }
    }
    false
}

/// Route one action. Returns true when something consumed it: for directions, when the focused element took
/// the arrow or the focus engine was asked to move; for accept, always; for buttons, when a handler on the
/// top layer accepted it. Directions and accept are dropped (handled = false) while input is frozen.
pub fn dispatch_action(action: impl Into<Action>, source: ActionSource) -> bool {
    let action = action.into();
    let frozen = is_input_frozen();
    let handled = match action.route() {
        Route::Direction(direction) => {
            if frozen {
                false
            } else {
                let focus = FOCUS_CALLS.cloned();
                if !focus.press_arrow(direction) {
                    focus.navigate_by_direction(direction, FocusDetails::source(source.as_str()));
                }
                true
            }
        }
        Route::Accept => {
            if !frozen {
                FOCUS_CALLS.cloned().press_enter();
            }
            !frozen
        }
        // A direction in disguise: frozen like the plain one it falls back to.
        Route::Button(ButtonAction::SectionPrev | ButtonAction::SectionNext) if frozen => false,
        Route::Button(button) => dispatch_button(button, source),
    };
    // The live list, as iterating a JS Set: a listener removed by an earlier one is not called any more, one added
    // meanwhile is (ids only grow, so the list is in their order).
    let mut last = 0;
    while let Some((id, listener)) =
        LISTENERS.with_ref(|list| list.iter().find(|(id, _)| *id > last).cloned())
    {
        last = id;
        listener(action, source, handled);
    }
    handled
}

/// Test helper: forget every layer and registration except the root layer.
pub fn reset_action_bus() {
    LAYERS.set(vec![ROOT_LAYER.to_string()]);
    LAYER_FOCUS_KEYS.set(HashMap::new());
    LAYER_ORDERS.set(HashMap::new());
    NEXT_ORDER.set(1);
    REGISTRATIONS.set(HashMap::new());
    LISTENERS.set(Vec::new());
    LAYER_LISTENERS.set(Vec::new());
    FROZEN.set(false);
}
