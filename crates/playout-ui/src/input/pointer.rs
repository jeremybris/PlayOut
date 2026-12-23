//! Pointer handling: the input method from the pointer type, the mouse back button, the cursor that hides while a
//! gamepad drives the UI, and where the mouse really is.

use std::cell::Cell;

use dioxus::html::geometry::ClientPoint;

use super::actions::{dispatch_action, Action, ActionSource};
use crate::dom::{listen, listen_sync, DomEvent, EventReply, ListenOptions, NodeRef};
use crate::react::Unsubscribe;
use crate::rt::{self, Timer};
use crate::state::ui::{InputMethod, UI_STORE};
use crate::window_local::WindowLocal;

/// Mouse cursor hides this long after the last pointer move while a gamepad drives the UI.
const CURSOR_HIDE_MS: u64 = 2000;

static HIDE_TIMER: WindowLocal<Cell<Option<Timer>>> = WindowLocal::new(|| Cell::new(None));

/// `{ clientX, clientY }` of a mouse event: made from a `DomEvent`, or from a Dioxus handler's
/// `evt.client_coordinates()`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MousePosition {
    pub client_x: f64,
    pub client_y: f64,
}

impl From<&DomEvent> for MousePosition {
    fn from(event: &DomEvent) -> Self {
        Self {
            client_x: event.client_x,
            client_y: event.client_y,
        }
    }
}

impl From<ClientPoint> for MousePosition {
    fn from(point: ClientPoint) -> Self {
        Self {
            client_x: point.x,
            client_y: point.y,
        }
    }
}

/// `{ movementX, movementY }` of a mouse event. Dioxus' own events do not carry them: use a `dom::listen` listener.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MouseMovement {
    pub movement_x: f64,
    pub movement_y: f64,
}

impl From<&DomEvent> for MouseMovement {
    fn from(event: &DomEvent) -> Self {
        Self {
            movement_x: event.movement_x,
            movement_y: event.movement_y,
        }
    }
}

/// Where the mouse cursor really is: updated by pointermove events with motion and by mouse pointerdown.
/// Chromium dispatches pointerenter/pointerover boundary events without any physical movement whenever the
/// element under a stationary cursor changes (scrollIntoView, the row stack's translateY), and those must
/// not count as hover.
static LAST_MOUSE: WindowLocal<Cell<Option<MousePosition>>> = WindowLocal::new(|| Cell::new(None));

/// Remember the cursor position of a real mouse event (a move with motion, a button press).
pub fn note_mouse_position(event: impl Into<MousePosition>) {
    LAST_MOUSE.set(Some(event.into()));
}

/// True for a mouse pointerenter that happened without the cursor moving: the element slid under a parked
/// cursor, so it is not a hover. The first enter ever seen (the window appeared under a parked cursor:
/// Windows posts a motionless mouse move to the new window) is synthetic too; it records the position so
/// that a later enter elsewhere, which can only come from real motion, counts. A control under a cursor
/// that then really moves gets its hover from that pointermove (`use_focusable_control`).
pub fn is_synthetic_mouse_enter(event: impl Into<MousePosition>) -> bool {
    let position = event.into();
    match LAST_MOUSE.get() {
        None => {
            note_mouse_position(position);
            true
        }
        Some(last) => last == position,
    }
}

/// True for a mouse pointermove that carries no motion (Chromium's boundary / window-shown moves).
pub fn is_stationary_move(event: impl Into<MouseMovement>) -> bool {
    let movement = event.into();
    movement.movement_x == 0.0 && movement.movement_y == 0.0
}

/// Forget the cursor position (the stop function of [`start_pointer`], tests).
pub fn reset_pointer_state() {
    LAST_MOUSE.set(None);
}

fn show_cursor() {
    NodeRef::html().set_data("cursor", None);
    rt::clear_timeout(HIDE_TIMER.replace(None));
}

fn schedule_cursor_hide() {
    rt::clear_timeout(HIDE_TIMER.replace(None));
    HIDE_TIMER.set(Some(rt::set_timeout(CURSOR_HIDE_MS, || {
        HIDE_TIMER.set(None);
        if UI_STORE.get_state().input_method == InputMethod::Gamepad {
            NodeRef::html().set_data("cursor", Some("hidden"));
        }
    })));
}

fn on_pointer_move(event: &DomEvent) {
    if event.pointer_type == "mouse" {
        // A stationary cursor never switches the input method (the window appearing under it, scrolling).
        if is_stationary_move(event) {
            return;
        }
        note_mouse_position(event);
        UI_STORE.set_input_method(InputMethod::Mouse);
        show_cursor();
    } else {
        UI_STORE.set_input_method(InputMethod::Touch);
    }
}

fn on_pointer_down(event: &DomEvent) -> EventReply {
    if event.pointer_type != "mouse" {
        UI_STORE.set_input_method(InputMethod::Touch);
        return EventReply::NONE;
    }
    note_mouse_position(event);
    UI_STORE.set_input_method(InputMethod::Mouse);
    show_cursor();
    // Mouse "back" button (button 3) = B.
    if event.button == 3 {
        dispatch_action(Action::Back, ActionSource::Mouse);
        return EventReply::PREVENT_DEFAULT;
    }
    EventReply::NONE
}

fn on_mouse_up(event: &DomEvent) -> EventReply {
    // Chromium navigates history on back/forward buttons at mouseup; the renderer has no history to go to.
    if event.button == 3 || event.button == 4 {
        EventReply::PREVENT_DEFAULT
    } else {
        EventReply::NONE
    }
}

fn on_context_menu(event: &DomEvent) -> EventReply {
    // No browser context menu in a dashboard UI (text fields keep theirs).
    if event.target.is_input() || event.target.is_textarea() {
        EventReply::NONE
    } else {
        EventReply::PREVENT_DEFAULT
    }
}

/// Pointer handling: sets the input method from the pointer type ('mouse' / 'touch'), maps the mouse back button
/// to B, auto-hides the cursor while the gamepad is in use and tracks the real cursor position so hover
/// handlers can tell a boundary event under a parked cursor from a real hover. Returns the stop function.
pub fn start_pointer() -> Unsubscribe {
    let window = NodeRef::window();
    // PORT-NOTE: every move, not `CAPTURE_FRAME` (only the newest of a frame): a motionless boundary move right after a
    // real one would replace it, and the motion would never be noticed. Chromium itself sends moves about once a frame.
    let off_move = listen(
        window,
        "pointermove",
        ListenOptions::CAPTURE,
        on_pointer_move,
    );
    let off_down = listen_sync(
        window,
        "pointerdown",
        ListenOptions::CAPTURE,
        on_pointer_down,
    );
    let off_up = listen_sync(window, "mouseup", ListenOptions::CAPTURE, on_mouse_up);
    let off_menu = listen_sync(
        window,
        "contextmenu",
        ListenOptions::DEFAULT,
        on_context_menu,
    );
    let unsubscribe = UI_STORE.subscribe(|state, previous| {
        if state.input_method == previous.input_method {
            return;
        }
        if state.input_method == InputMethod::Gamepad {
            schedule_cursor_hide();
        } else {
            show_cursor();
        }
    });
    if UI_STORE.get_state().input_method == InputMethod::Gamepad {
        schedule_cursor_hide();
    }
    Box::new(move || {
        off_move();
        off_down();
        off_up();
        off_menu();
        unsubscribe();
        show_cursor();
        reset_pointer_state();
    })
}
