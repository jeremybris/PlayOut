//! The gamepads: `navigator.getGamepads()` read on every animation frame (or a [`GamepadSource`] on a timer), with
//! edge detection and direction repeat, dispatched as actions.
//!
//! PORT-NOTE: the original called `navigator.getGamepads()` and `document.hasFocus()` inside the frame callback. Here
//! the page sends both with each frame (`dom::gamepad_frames`), so "now" is always the last frame's reading.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::api::PlayOutApi;
use playout_shared::overlay::{PadInfo, PAD_BUTTONS};
use playout_shared::types::{InputSettings, PlayOutEvent, PlayOutEventName};

use super::actions::{self, Action, ActionSource, Direction};
use super::focus;
use super::stick_scroll;
use super::stick_scroll_x;
use crate::api_ctx;
use crate::dom::{
    self, listen, DomEvent, Frame, GamepadButton, GamepadSnapshot, ListenOptions, NodeRef,
};
use crate::react::Unsubscribe;
use crate::rt::{self, Timer};
use crate::state::settings::current_settings;
use crate::state::ui::{InputMethod, UI_STORE};
use crate::window_local::WindowLocal;

/// A `Gamepad` as it was at one moment.
pub type Gamepad = GamepadSnapshot;

/// The type of [`STANDARD_BUTTONS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandardButtons {
    pub a: usize,
    pub b: usize,
    pub x: usize,
    pub y: usize,
    pub lb: usize,
    pub rb: usize,
    pub lt: usize,
    pub rt: usize,
    pub select: usize,
    pub start: usize,
    pub ls: usize,
    pub rs: usize,
    pub up: usize,
    pub down: usize,
    pub left: usize,
    pub right: usize,
    pub guide: usize,
}

/// W3C "standard" mapping button indices.
pub const STANDARD_BUTTONS: StandardButtons = StandardButtons {
    a: 0,
    b: 1,
    x: 2,
    y: 3,
    lb: 4,
    rb: 5,
    lt: 6,
    rt: 7,
    select: 8,
    start: 9,
    ls: 10,
    rs: 11,
    up: 12,
    down: 13,
    left: 14,
    right: 15,
    guide: 16,
};

/// Buttons that produce actions on their rising edge.
const BUTTON_ACTIONS: [(usize, Action); 10] = [
    (STANDARD_BUTTONS.a, Action::Accept),
    (STANDARD_BUTTONS.b, Action::Back),
    (STANDARD_BUTTONS.x, Action::X),
    (STANDARD_BUTTONS.y, Action::Y),
    (STANDARD_BUTTONS.lb, Action::Lb),
    (STANDARD_BUTTONS.rb, Action::Rb),
    (STANDARD_BUTTONS.lt, Action::Lt),
    (STANDARD_BUTTONS.rt, Action::Rt),
    (STANDARD_BUTTONS.select, Action::Select),
    (STANDARD_BUTTONS.start, Action::Start),
];

/// Analog buttons (triggers) count as pressed above this value.
const PRESS_THRESHOLD: f64 = 0.5;
/// A stick direction fires when the dominant axis passes this...
const STICK_PRESS: f64 = 0.5;
/// ...and holds until it drops below this (hysteresis).
const STICK_RELEASE: f64 = 0.35;
/// After this many repeats the interval drops to the fast rate.
const FAST_AFTER_REPEATS: u32 = 6;
const FAST_REPEAT_MS: f64 = 60.0;
const FAST_REPEAT_FULL_DEFLECTION_MS: f64 = 40.0;
/// Section jumps (D-pad up / down in the library) repeat no faster than this while held.
const SECTION_REPEAT_MS: f64 = 220.0;
/// Rumble on accept.
const ACCEPT_RUMBLE_MS: f64 = 24.0;
const ACCEPT_RUMBLE_STRENGTH: f64 = 0.25;

/// What is known of one pad. Shared (`Rc`): a dispatched action may pause the pads or stop the polling, which changes
/// the states while one of them is being read, so no borrow is held across a dispatch.
#[derive(Default)]
struct PadState {
    /// Pressed or not, by standard button index.
    buttons: [bool; 17],
    /// Combined D-pad / left-stick direction currently held.
    direction: Option<Direction>,
    /// Whether `direction` comes from the D-pad (it wins over the stick).
    from_dpad: bool,
    /// Stick-only direction, kept separately for hysteresis.
    stick_direction: Option<Direction>,
    /// Right-stick direction (edge-triggered: no repeat, never moves focus).
    right_stick: Option<Direction>,
    /// The held right stick's up / down went unhandled: what it scrolls while held (input/stick_scroll.rs).
    right_stick_scrolls: Option<NodeRef>,
    /// Counts the changes of `right_stick`: what to scroll is looked up in the page, and an answer that arrives after
    /// the stick has moved on is dropped.
    right_stick_turn: u64,
    /// When the right stick last scrolled (the next frame scrolls for the time since).
    right_stick_at: f64,
    direction_since: f64,
    last_repeat: f64,
    repeats: u32,
    /// The last press of the held direction was taken as a section jump (slower repeat).
    section_jump: bool,
    /// The direction was already held while paused: it never repeats (only a new direction counts).
    held_through_pause: bool,
}

type SharedPadState = Rc<RefCell<PadState>>;

static PADS: WindowLocal<RefCell<IndexMap<u32, SharedPadState>>> =
    WindowLocal::new(|| RefCell::new(IndexMap::new()));
static ACTIVE_INDEX: WindowLocal<Cell<Option<u32>>> = WindowLocal::new(|| Cell::new(None));
/// Stops the page's frame loop (what the pending `requestAnimationFrame` was).
pub(super) static FRAME_LOOP: WindowLocal<RefCell<Option<Unsubscribe>>> =
    WindowLocal::new(|| RefCell::new(None));
/// Removes the window and document listeners of the running poller.
static WINDOW_LISTENERS: WindowLocal<RefCell<Vec<Unsubscribe>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));
static RUNNING: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// [`set_gamepad_paused`]: the pads are read (to keep the held state) but nothing is dispatched.
static PAUSED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// [`set_gamepad_needs_focus`]: this window acts on the pads only while it is the active window. Chromium hands the
/// pads to every window, also one behind a game or on another screen, so without this the game's menu presses would
/// also move around (and press A on) PlayOut's own menus, opening its on-screen keyboard over the game.
static NEEDS_FOCUS: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// [`set_gamepad_active_elsewhere`]: the window counts as active although its document lost the focus (the in-app web
/// viewer's page, a view inside the same window, has it once clicked).
static ACTIVE_ELSEWHERE: WindowLocal<RefCell<Option<Rc<dyn Fn() -> bool>>>> =
    WindowLocal::new(|| RefCell::new(None));
/// Whether the last frame dispatched nothing (paused, or this window not active).
static IDLE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// After this window becomes the active one again (a game closed, or Windows handed the foreground back for a moment
/// while a game starts), presses are only recorded until this time: a press meant for the game (A on its Exit, or on a
/// dialog it shows while starting) must not land on PlayOut's focused control (Play would start the game again; a
/// text field would open the on-screen keyboard).
static SETTLE_UNTIL: WindowLocal<Cell<f64>> = WindowLocal::new(|| Cell::new(0.0));
/// How long a window that just became active only records the pads.
pub const ACTIVE_SETTLE_MS: f64 = 500.0;
/// Pads whose state was dropped while the window was hidden: their next reading is only recorded (a button held then,
/// A still down from a game's Exit, is not a new press). A pad never seen before is not in here: Chromium shows a pad
/// to a page only with the press that reveals it, and that first press must count.
static FORGOTTEN: WindowLocal<RefCell<HashSet<u32>>> =
    WindowLocal::new(|| RefCell::new(HashSet::new()));
/// `navigator.getGamepads()` and `document.hasFocus()` as of the last frame.
static PAGE_PADS: WindowLocal<RefCell<Vec<Option<Gamepad>>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));
static PAGE_HAS_FOCUS: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(true));

/// Where the pads come from instead of `navigator.getGamepads` ([`set_gamepad_source`]): the in-game overlay's
/// offscreen page is never focused and Chromium gives it no pads, so it reads the ones PlayOut's controller reader
/// sends ([`create_overlay_pad_source`]).
pub trait GamepadSource {
    /// The pads right now, at their index (gaps are `None`), as `navigator.getGamepads()` returns them.
    fn get_gamepads(&self) -> Vec<Option<Gamepad>>;
    /// Changes whenever every pad's state must be forgotten (the overlay opened or closed): the next reading of each
    /// pad is only recorded, so buttons still held then (the home combo, the B that closed it) are not new presses.
    fn epoch(&self) -> u64;
}

/// How often a [`GamepadSource`] is read: on a timer, since an offscreen page's animation frames are throttled.
pub const SOURCE_POLL_MS: u64 = 16;

static SOURCE: WindowLocal<RefCell<Option<Rc<dyn GamepadSource>>>> =
    WindowLocal::new(|| RefCell::new(None));
pub(super) static SOURCE_TIMER: WindowLocal<Cell<Option<Timer>>> =
    WindowLocal::new(|| Cell::new(None));
static SOURCE_EPOCH: WindowLocal<Cell<Option<u64>>> = WindowLocal::new(|| Cell::new(None));

/// Gets the answer of [`GamepadCalls::stick_scroll_target`].
pub(super) type FoundTarget = Box<dyn FnOnce(Option<NodeRef>)>;

/// What the poller asks of the other modules: the seam the tests replace (the original mocked the modules).
pub(super) trait GamepadCalls {
    fn dispatch_action(&self, action: Action, source: ActionSource) -> bool;
    fn release_enter(&self);
    fn stick_scroll_target(&self, found: FoundTarget);
    fn stick_scroll(&self, target: NodeRef, deflection: f64, ms: f64);
    fn dispatch_stick_x(&self, deflection: f64, ms: f64) -> bool;
    fn input_settings(&self) -> InputSettings;
    fn set_input_method(&self, method: InputMethod);
}

struct AppCalls;

impl GamepadCalls for AppCalls {
    fn dispatch_action(&self, action: Action, source: ActionSource) -> bool {
        actions::dispatch_action(action, source)
    }
    fn release_enter(&self) {
        focus::release_enter();
    }
    fn stick_scroll_target(&self, found: FoundTarget) {
        rt::spawn_detached(async move { found(stick_scroll::stick_scroll_target().await) });
    }
    fn stick_scroll(&self, target: NodeRef, deflection: f64, ms: f64) {
        stick_scroll::stick_scroll(target, deflection, ms);
    }
    fn dispatch_stick_x(&self, deflection: f64, ms: f64) -> bool {
        stick_scroll_x::dispatch_stick_x(deflection, ms)
    }
    fn input_settings(&self) -> InputSettings {
        current_settings().input.clone()
    }
    fn set_input_method(&self, method: InputMethod) {
        UI_STORE.set_input_method(method);
    }
}

pub(super) static CALLS: WindowLocal<RefCell<Rc<dyn GamepadCalls>>> =
    WindowLocal::new(|| RefCell::new(Rc::new(AppCalls) as Rc<dyn GamepadCalls>));

fn calls() -> Rc<dyn GamepadCalls> {
    CALLS.cloned()
}

fn has_source() -> bool {
    SOURCE.with_ref(Option::is_some)
}

fn active_elsewhere() -> bool {
    // Copied out first: the callback is not ours.
    ACTIVE_ELSEWHERE.cloned().is_some_and(|active| active())
}

fn window_active() -> bool {
    PAGE_HAS_FOCUS.get() || active_elsewhere()
}

fn is_pressed(button: Option<&GamepadButton>) -> bool {
    button.is_some_and(|button| button.pressed || button.value > PRESS_THRESHOLD)
}

fn axis(pad: &Gamepad, index: usize) -> f64 {
    pad.axes.get(index).copied().unwrap_or(0.0)
}

fn swap_ab(action: Action, swap: bool) -> Action {
    match action {
        Action::Accept if swap => Action::Back,
        Action::Back if swap => Action::Accept,
        other => other,
    }
}

/// Dominant-axis stick direction with a radial dead zone and press/release hysteresis.
fn stick_direction(
    x: f64,
    y: f64,
    deadzone: f64,
    previous: Option<Direction>,
) -> Option<Direction> {
    if x.hypot(y) < deadzone {
        return None;
    }
    let (ax, ay) = (x.abs(), y.abs());
    let dominant = if ax >= ay {
        if x > 0.0 {
            Direction::Right
        } else {
            Direction::Left
        }
    } else if y > 0.0 {
        Direction::Down
    } else {
        Direction::Up
    };
    let needed = if previous == Some(dominant) {
        STICK_RELEASE
    } else {
        STICK_PRESS
    };
    (ax.max(ay) >= needed).then_some(dominant)
}

/// The stick's `value` past the dead zone, scaled to -1..1, so a light push is slow.
fn past_deadzone(value: f64, deadzone: f64) -> f64 {
    let past = (value.abs() - deadzone).max(0.0) / (1.0 - deadzone).max(0.01);
    value.signum() * past
}

struct DirectionReading {
    direction: Option<Direction>,
    deflection: f64,
    from_dpad: bool,
}

fn read_direction(pad: &Gamepad, state: &mut PadState, deadzone: f64) -> DirectionReading {
    let dpad = [
        (STANDARD_BUTTONS.up, Direction::Up),
        (STANDARD_BUTTONS.down, Direction::Down),
        (STANDARD_BUTTONS.left, Direction::Left),
        (STANDARD_BUTTONS.right, Direction::Right),
    ]
    .into_iter()
    .find(|(index, _)| is_pressed(pad.buttons.get(*index)))
    .map(|(_, direction)| direction);
    let (x, y) = (axis(pad, 0), axis(pad, 1));
    state.stick_direction = stick_direction(x, y, deadzone, state.stick_direction);
    if dpad.is_some() {
        return DirectionReading {
            direction: dpad,
            deflection: 1.0,
            from_dpad: true,
        };
    }
    DirectionReading {
        direction: state.stick_direction,
        deflection: match state.stick_direction {
            Some(_) => x.abs().max(y.abs()),
            None => 0.0,
        },
        from_dpad: false,
    }
}

/// One press of a held direction. D-pad up / down are offered as section jumps first; a press nobody takes as a
/// jump (outside the library grid, first / last section) moves focus like any direction. Returns whether it jumped.
fn press_direction(direction: Direction, from_dpad: bool) -> bool {
    let jump = match direction {
        Direction::Up if from_dpad => Some(Action::SectionPrev),
        Direction::Down if from_dpad => Some(Action::SectionNext),
        _ => None,
    };
    if let Some(jump) = jump {
        if calls().dispatch_action(jump, ActionSource::Gamepad) {
            return true;
        }
    }
    calls().dispatch_action(direction.into(), ActionSource::Gamepad);
    false
}

/// Right stick up / down: edge-triggered actions (rs-up / rs-down, for a view that takes them), never focus movement or
/// repeat. When no view takes the press, the stick scrolls the menu instead, smoothly for as long as it is held
/// (input/stick_scroll.rs). Held left / right, it scrolls sideways what the top layer registered for that
/// (input/stick_scroll_x.rs: the Library's tab strip).
fn poll_right_stick(pad: &Gamepad, state: &SharedPadState, deadzone: f64, now: f64) {
    let (x, y) = (axis(pad, 2), axis(pad, 3));
    let previous = state.borrow().right_stick;
    let next = stick_direction(x, y, deadzone, previous);
    if next != previous {
        let turn = {
            let mut state = state.borrow_mut();
            state.right_stick = next;
            state.right_stick_scrolls = None;
            state.right_stick_turn += 1;
            // The first sideways frame scrolls for one frame's time, not for the time since the stick last moved.
            state.right_stick_at = now - 16.0;
            state.right_stick_turn
        };
        let press = match next {
            Some(Direction::Up) => Some(Action::RsUp),
            Some(Direction::Down) => Some(Action::RsDown),
            _ => None,
        };
        if let Some(press) = press {
            mark_active(pad);
            if !calls().dispatch_action(press, ActionSource::Gamepad) {
                // PORT-NOTE: the target is found in the page, so it arrives a frame or so later; `right_stick_at`
                // stays at the press until then, so the first scroll makes up for the wait.
                let state = state.clone();
                calls().stick_scroll_target(Box::new(move |target| {
                    let mut state = state.borrow_mut();
                    if state.right_stick_turn == turn {
                        state.right_stick_scrolls = target;
                    }
                }));
            }
        }
    }
    let (held, scrolls, since) = {
        let state = state.borrow();
        (
            state.right_stick,
            state.right_stick_scrolls,
            now - state.right_stick_at,
        )
    };
    match held {
        // Held sideways: what scrolls sideways (the Library's tab strip when its tabs do not fit) follows, smoothly.
        Some(Direction::Left | Direction::Right) => {
            if calls().dispatch_stick_x(past_deadzone(x, deadzone), since) {
                mark_active(pad);
            }
            state.borrow_mut().right_stick_at = now;
        }
        Some(Direction::Up | Direction::Down) => {
            if let Some(target) = scrolls {
                calls().stick_scroll(target, past_deadzone(y, deadzone), since);
                state.borrow_mut().right_stick_at = now;
            }
        }
        None => {}
    }
}

fn mark_active(pad: &Gamepad) {
    ACTIVE_INDEX.set(Some(pad.index));
    calls().set_input_method(InputMethod::Gamepad);
}

fn state_of(pad: &Gamepad) -> SharedPadState {
    PADS.with_mut(|pads| pads.entry(pad.index).or_default().clone())
}

/// While paused: record what is held without dispatching anything, so a button or direction still held when the
/// pause ends is not taken as a fresh press (the B that closed the overlay must not also run 'back' here) and a
/// held direction does not start repeating.
fn track_pad(pad: &Gamepad) {
    let deadzone = calls().input_settings().deadzone;
    let state = state_of(pad);
    let mut state = state.borrow_mut();
    for (index, _) in BUTTON_ACTIONS {
        state.buttons[index] = is_pressed(pad.buttons.get(index));
    }
    state.right_stick_scrolls = None;
    state.right_stick_turn += 1;
    state.right_stick = stick_direction(axis(pad, 2), axis(pad, 3), deadzone, state.right_stick);
    let reading = read_direction(pad, &mut state, deadzone);
    state.direction = reading.direction;
    state.from_dpad = reading.from_dpad;
    state.repeats = 0;
    state.section_jump = false;
    state.held_through_pause = reading.direction.is_some();
}

fn poll_pad(pad: &Gamepad, now: f64) {
    let input = calls().input_settings();
    let state = state_of(pad);

    for (index, action) in BUTTON_ACTIONS {
        let pressed = is_pressed(pad.buttons.get(index));
        let was = std::mem::replace(&mut state.borrow_mut().buttons[index], pressed);
        if pressed == was {
            continue;
        }
        let mapped = swap_ab(action, input.swap_ab);
        if pressed {
            mark_active(pad);
            calls().dispatch_action(mapped, ActionSource::Gamepad);
            if mapped == Action::Accept {
                rumble(None, None);
            }
        } else if mapped == Action::Accept {
            calls().release_enter();
        }
    }

    poll_right_stick(pad, &state, input.deadzone, now);

    let reading = read_direction(pad, &mut state.borrow_mut(), input.deadzone);
    let DirectionReading {
        direction,
        deflection,
        from_dpad,
    } = reading;
    let changed = {
        let state = state.borrow();
        direction != state.direction || from_dpad != state.from_dpad
    };
    if changed {
        {
            let mut state = state.borrow_mut();
            state.direction = direction;
            state.from_dpad = from_dpad;
            state.direction_since = now;
            state.last_repeat = now;
            state.repeats = 0;
            state.section_jump = false;
            state.held_through_pause = false;
        }
        if let Some(direction) = direction {
            mark_active(pad);
            let jumped = press_direction(direction, from_dpad);
            state.borrow_mut().section_jump = jumped;
        }
        return;
    }
    let Some(direction) = direction else { return };
    {
        let mut state = state.borrow_mut();
        if state.held_through_pause {
            return;
        }
        if now - state.direction_since < input.repeat_delay_ms as f64 {
            return;
        }
        let mut rate = input.repeat_rate_ms as f64;
        if state.section_jump {
            rate = rate.max(SECTION_REPEAT_MS);
        } else if state.repeats >= FAST_AFTER_REPEATS {
            rate = rate.min(if deflection >= 0.9 {
                FAST_REPEAT_FULL_DEFLECTION_MS
            } else {
                FAST_REPEAT_MS
            });
        }
        if now - state.last_repeat < rate {
            return;
        }
        state.last_repeat = now;
        state.repeats += 1;
    }
    let jumped = press_direction(direction, from_dpad);
    let mut state = state.borrow_mut();
    if state.section_jump && !jumped {
        // The held jumps reached the first / last section and fell back to a plain move: start over with the
        // normal delay instead of racing on at the fast rate out of the grid.
        state.direction_since = now;
        state.repeats = 0;
    }
    state.section_jump = jumped;
}

fn read_gamepads() -> Vec<Option<Gamepad>> {
    match SOURCE.cloned() {
        Some(source) => source.get_gamepads(),
        None => PAGE_PADS.cloned(),
    }
}

fn poll(now: f64) {
    if !RUNNING.get() {
        return;
    }
    let source = SOURCE.cloned();
    if let Some(source) = &source {
        let epoch = Some(source.epoch());
        if epoch != SOURCE_EPOCH.get() {
            SOURCE_EPOCH.set(epoch);
            settle_held();
            PADS.take();
            FORGOTTEN.take();
        }
    }
    let list = read_gamepads();
    // A source's page is never focused (nor visible): the focus gate is for the windows Chromium hands the pads to.
    let gated = NEEDS_FOCUS.get() && source.is_none();
    let paused = PAUSED.get();
    let now_idle = paused || (gated && !window_active());
    let was_idle = IDLE.get();
    if now_idle && !was_idle {
        settle_held();
    }
    if !now_idle && was_idle && gated && !paused {
        SETTLE_UNTIL.set(now + ACTIVE_SETTLE_MS);
    }
    IDLE.set(now_idle);
    let settling = now < SETTLE_UNTIL.get();
    let mut seen = HashSet::new();
    for pad in list.iter().flatten().filter(|pad| pad.connected) {
        seen.insert(pad.index);
        let known = PADS.with_ref(|pads| pads.contains_key(&pad.index));
        let was_forgotten = FORGOTTEN.with_ref(|forgotten| forgotten.contains(&pad.index));
        // From a source a pad is not revealed by a press (as in Chromium): its first reading is only recorded.
        if now_idle || settling || was_forgotten || (source.is_some() && !known) {
            track_pad(pad);
            FORGOTTEN.with_mut(|forgotten| forgotten.remove(&pad.index));
        } else {
            poll_pad(pad, now);
        }
    }
    if source.is_some() {
        // A source has no disconnect event: a pad gone from its list is forgotten (and is new when it comes back).
        PADS.with_mut(|pads| pads.retain(|index, _| seen.contains(index)));
        if ACTIVE_INDEX
            .get()
            .is_some_and(|index| !seen.contains(&index))
        {
            ACTIVE_INDEX.set(None);
        }
    }
}

/// One animation frame of the page.
pub(super) fn on_frame(frame: &Frame) {
    PAGE_HAS_FOCUS.set(frame.has_focus);
    PAGE_PADS.set(frame.pads.clone());
    poll(frame.now);
}

fn on_disconnected(event: &DomEvent) {
    let Some(gamepad) = &event.gamepad else {
        return;
    };
    PADS.with_mut(|pads| pads.shift_remove(&gamepad.index));
    FORGOTTEN.with_mut(|forgotten| forgotten.remove(&gamepad.index));
    if ACTIVE_INDEX.get() == Some(gamepad.index) {
        ACTIVE_INDEX.set(None);
    }
    tracing::info!("[playout:gamepad] gamepad disconnected: {}", gamepad.id);
}

fn on_connected(event: &DomEvent) {
    let Some(gamepad) = &event.gamepad else {
        return;
    };
    let mapping = match gamepad.mapping.as_str() {
        "" => "none",
        mapping => mapping,
    };
    tracing::info!(
        "[playout:gamepad] gamepad connected: {} (mapping: {mapping})",
        gamepad.id
    );
    if gamepad.mapping != "standard" {
        tracing::warn!("[playout:gamepad] non-standard mapping; using standard indices anyway");
    }
}

/// Held buttons must not fire phantom releases after the window was hidden: forget every state. Each pad is then read
/// again on its first frame without dispatching ([`poll`]), and the window settles once it is visible again.
pub(super) fn on_visibility_change(event: &DomEvent) {
    if has_source() {
        return;
    }
    if event.hidden {
        let pads = PADS.take();
        FORGOTTEN.with_mut(|forgotten| forgotten.extend(pads.keys().copied()));
    } else if NEEDS_FOCUS.get() {
        SETTLE_UNTIL.set(event.time_stamp + ACTIVE_SETTLE_MS);
    }
}

/// The window's own focus events, which arrive even when no animation frame runs (a window minimized the moment a game
/// starts may never draw another frame before it loses the focus): losing the focus ends held repeats at once, and
/// getting it back starts the settle.
pub(super) fn on_window_blur() {
    if !NEEDS_FOCUS.get() || has_source() || active_elsewhere() {
        return;
    }
    settle_held();
    IDLE.set(true);
}

/// PORT-NOTE: the event's own time stamp is used for `performance.now()`: it is on the page's clock, as the frames are.
pub(super) fn on_window_focus(event: &DomEvent) {
    if NEEDS_FOCUS.get() && !has_source() {
        SETTLE_UNTIL.set(event.time_stamp + ACTIVE_SETTLE_MS);
    }
}

/// Start reading the pads on every animation frame (a [`GamepadSource`] every [`SOURCE_POLL_MS`] instead) and
/// dispatch actions with edge detection and direction repeat (`settings.input.repeat_delay_ms` / `repeat_rate_ms`).
/// Returns the stop function.
pub fn start_gamepad_polling() -> Unsubscribe {
    if RUNNING.replace(true) {
        return Box::new(stop_gamepad_polling);
    }
    let window = NodeRef::window();
    let default = ListenOptions::DEFAULT;
    WINDOW_LISTENERS.set(vec![
        listen(window, "gamepadconnected", default, on_connected),
        listen(window, "gamepaddisconnected", default, on_disconnected),
        listen(
            NodeRef::document(),
            "visibilitychange",
            default,
            on_visibility_change,
        ),
        listen(window, "blur", default, |_event| on_window_blur()),
        listen(window, "focus", default, on_window_focus),
    ]);
    if has_source() {
        SOURCE_EPOCH.set(None);
        SOURCE_TIMER.set(Some(rt::set_interval(SOURCE_POLL_MS, || {
            poll(rt::performance_now())
        })));
    } else {
        FRAME_LOOP.set(Some(dom::gamepad_frames(on_frame)));
    }
    Box::new(stop_gamepad_polling)
}

fn stop_gamepad_polling() {
    if !RUNNING.replace(false) {
        return;
    }
    if let Some(stop) = FRAME_LOOP.take() {
        stop();
    }
    rt::clear_interval(SOURCE_TIMER.replace(None));
    for off in WINDOW_LISTENERS.take() {
        off();
    }
    PADS.take();
    IDLE.set(false);
    SETTLE_UNTIL.set(0.0);
    FORGOTTEN.take();
}

/// Pause or resume dispatching gamepad actions in this window (PlayOut's main window while the overlay is open over
/// it: both windows see the same pads). Pausing ends any held repeat and an A press in progress; while paused the
/// pads are still read, so buttons and directions held across the change do not fire when it resumes.
pub fn set_gamepad_paused(next: bool) {
    if PAUSED.replace(next) == next {
        return;
    }
    if next {
        settle_held();
    }
}

/// Act on the pads only while this window is the active one (PlayOut's main window; the overlay window is on screen
/// only while it is open). Losing the focus ends held repeats like a pause, and buttons held when it comes back are
/// not taken as fresh presses.
pub fn set_gamepad_needs_focus(next: bool) {
    NEEDS_FOCUS.set(next);
}

/// While set, the focus gate also passes when `active()` is true: PlayOut's window is the foreground one but a view
/// inside it has the keyboard focus (the in-app web viewer's page, web_viewer.rs). `None`: the document's focus only.
pub fn set_gamepad_active_elsewhere(active: Option<Rc<dyn Fn() -> bool>>) {
    ACTIVE_ELSEWHERE.set(active);
}

/// Read the pads from `next` instead of `navigator.getGamepads()` (`None`: back to the browser's). The focus and
/// visibility gates do not apply to a source (its page is never focused); everything else (repeat, settle, pause) is
/// the same. Polling restarts when it is running.
pub fn set_gamepad_source(next: Option<Rc<dyn GamepadSource>>) {
    // The same object (its address; the vtable half of the pointer means nothing).
    let address = |source: &Rc<dyn GamepadSource>| Rc::as_ptr(source) as *const ();
    if SOURCE.with_ref(|current| current.as_ref().map(address)) == next.as_ref().map(address) {
        return;
    }
    let was_running = RUNNING.get();
    if was_running {
        stop_gamepad_polling();
    }
    SOURCE.set(next);
    if was_running {
        // The stop function is not needed: whoever started the polling first still holds an equal one.
        drop(start_gamepad_polling());
    }
}

/// A pad as the controller reader reports it (`PadInfo`), shaped as a standard-mapping [`Gamepad`]: PadButton bit i is
/// button i (the two orders are the same), the triggers' values come from `PadInfo::triggers` when sent, and the sticks
/// from `PadInfo::axes` (already -1..1, up negative). `timestamp` is 0 when left out.
pub fn gamepad_from_pad(info: &PadInfo, index: u32, timestamp: Option<f64>) -> Gamepad {
    let buttons = (0..PAD_BUTTONS.len())
        .map(|i| {
            let held = info.buttons & (1 << i) != 0;
            let trigger = if i == STANDARD_BUTTONS.lt {
                info.triggers.map(|[left, _]| left)
            } else if i == STANDARD_BUTTONS.rt {
                info.triggers.map(|[_, right]| right)
            } else {
                None
            };
            let value = trigger.unwrap_or(if held { 1.0 } else { 0.0 });
            GamepadButton {
                pressed: held || value > PRESS_THRESHOLD,
                value,
            }
        })
        .collect();
    Gamepad {
        index,
        id: info.name.clone(),
        connected: true,
        mapping: "standard".to_string(),
        timestamp: timestamp.unwrap_or(0.0),
        buttons,
        axes: info.axes.unwrap_or_default().to_vec(),
        can_rumble: false,
    }
}

/// `Pick<PlayOutApi, 'on'>`: where the events come from. The API itself is one; the tests bring their own.
///
/// PORT-NOTE: for the API the listeners go through `api_ctx::on`, which calls them on this window's thread (the API
/// calls its own from any thread).
pub trait EventSource {
    fn on_event(&self, event: PlayOutEventName, listener: Rc<dyn Fn(&PlayOutEvent)>)
        -> Unsubscribe;
}

impl EventSource for Arc<dyn PlayOutApi> {
    fn on_event(
        &self,
        event: PlayOutEventName,
        listener: Rc<dyn Fn(&PlayOutEvent)>,
    ) -> Unsubscribe {
        api_ctx::on(event, move |event| listener(event))
    }
}

#[derive(Default)]
struct OverlayPads {
    /// The index each pad id keeps.
    index_of: IndexMap<String, u32>,
    list: Vec<Option<Gamepad>>,
    epoch: u64,
    open: Option<bool>,
}

/// The in-game overlay's pads: see [`create_overlay_pad_source`].
pub struct OverlayPadSource {
    pads: Rc<RefCell<OverlayPads>>,
    off: RefCell<Vec<Unsubscribe>>,
}

impl OverlayPadSource {
    /// Stop listening.
    pub fn dispose(&self) {
        for off in self.off.take() {
            off();
        }
    }
}

impl GamepadSource for OverlayPadSource {
    fn get_gamepads(&self) -> Vec<Option<Gamepad>> {
        self.pads.borrow().list.clone()
    }

    fn epoch(&self) -> u64 {
        self.pads.borrow().epoch
    }
}

/// The in-game overlay's pads (docs/home-overlay.md, "In-game overlay"): PlayOut sends them with 'overlay:pad' while
/// the overlay is open. Each pad id keeps its index; opening or closing the overlay ('overlay:state') starts a new
/// epoch, so the buttons held then are not taken as presses. Returns the source; its
/// [`dispose`](OverlayPadSource::dispose) stops listening.
pub fn create_overlay_pad_source(events: impl EventSource) -> Rc<OverlayPadSource> {
    let pads = Rc::new(RefCell::new(OverlayPads::default()));
    let off_pads = events.on_event(PlayOutEventName::OverlayPad, {
        let pads = pads.clone();
        Rc::new(move |event: &PlayOutEvent| {
            let PlayOutEvent::OverlayPad(state) = event else {
                return;
            };
            let now = rt::performance_now();
            let mut pads = pads.borrow_mut();
            let mut next: Vec<Option<Gamepad>> = Vec::new();
            for info in &state.pads {
                let free = pads.index_of.len() as u32;
                let index = *pads.index_of.entry(info.id.clone()).or_insert(free);
                let place = index as usize;
                if next.len() <= place {
                    next.resize_with(place + 1, || None);
                }
                next[place] = Some(gamepad_from_pad(info, index, Some(now)));
            }
            pads.list = next;
        })
    });
    let off_state = events.on_event(PlayOutEventName::OverlayState, {
        let pads = pads.clone();
        Rc::new(move |event: &PlayOutEvent| {
            let PlayOutEvent::OverlayState(state) = event else {
                return;
            };
            // Only the in-game overlay's opens and closes count (this source serves the in-game page).
            let now = Some(state.open && state.ingame == Some(true));
            let mut pads = pads.borrow_mut();
            if now == pads.open {
                return;
            }
            pads.open = now;
            pads.epoch += 1;
            pads.list = Vec::new();
        })
    });
    Rc::new(OverlayPadSource {
        pads,
        off: RefCell::new(vec![off_pads, off_state]),
    })
}

/// End any held repeat and an A press in progress (dispatching stops).
fn settle_held() {
    let states: Vec<SharedPadState> = PADS.with_ref(|pads| pads.values().cloned().collect());
    for state in states {
        let pressing = {
            let mut state = state.borrow_mut();
            state.direction = None;
            state.repeats = 0;
            state.section_jump = false;
            state.buttons[STANDARD_BUTTONS.a] || state.buttons[STANDARD_BUTTONS.b]
        };
        if pressing {
            calls().release_enter();
        }
    }
}

/// Whether `set_gamepad_paused(true)` is in effect.
pub fn is_gamepad_paused() -> bool {
    PAUSED.get()
}

/// The most recently used gamepad, if still connected (as the last frame showed it).
pub fn active_gamepad() -> Option<Gamepad> {
    let index = ACTIVE_INDEX.get()? as usize;
    read_gamepads()
        .into_iter()
        .nth(index)
        .flatten()
        .filter(|pad| pad.connected)
}

/// Vibrate the active gamepad for `ms` (24 when left out) at `strength` (0..1, 0.25 when left out) when
/// `settings.input.vibration` is on. No-op without a haptic actuator.
pub fn rumble(ms: Option<f64>, strength: Option<f64>) {
    if !calls().input_settings().vibration {
        return;
    }
    let Some(pad) = active_gamepad().filter(|pad| pad.can_rumble) else {
        return;
    };
    let magnitude = strength.unwrap_or(ACCEPT_RUMBLE_STRENGTH).max(0.0).min(1.0);
    // A failure is logged by the page side.
    dom::rumble(
        pad.index,
        ms.unwrap_or(ACCEPT_RUMBLE_MS),
        magnitude,
        magnitude,
    );
}
