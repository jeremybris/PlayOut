//! The keyboard: keys translated into actions, and what a text field keeps for itself.

use super::actions::{dispatch_action, Action, ActionSource};
use super::focus::{get_current_focus_key, release_enter, Direction};
use crate::api::client::api;
use crate::dom::{
    listen, listen_sync, ops, Batch, DomEvent, DomTarget, EventReply, ListenOptions, NodeRef,
};
use crate::react::Unsubscribe;
use crate::rt;
use crate::spatial;
use crate::state::ui::{InputMethod, UI_STORE};

fn direction_key(key: &str) -> Option<Direction> {
    match key {
        "ArrowUp" => Some(Direction::Up),
        "ArrowDown" => Some(Direction::Down),
        "ArrowLeft" => Some(Direction::Left),
        "ArrowRight" => Some(Direction::Right),
        _ => None,
    }
}

/// Keyboard mapping (design spec 6.5):
/// arrows = directions, Enter/Space = accept, Escape/Backspace = back, Tab/Shift+Tab = next/previous section
/// (rb/lb), `[` `]` and Q E = lb/rb, PageUp/PageDown = lt/rt (sort / filters), F = x (favourite), ContextMenu = y
/// (game options), / Ctrl+F F3 F1 = select (search), F10/Ctrl+, = start (settings), Ctrl+Up/Down = previous / next
/// library section (the gamepad's right stick up / down), F11 = fullscreen toggle.
pub fn action_for_key(event: &DomEvent) -> Option<Action> {
    let modifier = event.has_modifier();
    let unmodified = |action: Action| (!modifier).then_some(action);
    if let Some(direction) = direction_key(&event.key) {
        if event.ctrl_key && !event.alt_key {
            match direction {
                Direction::Up => return Some(Action::SectionPrev),
                Direction::Down => return Some(Action::SectionNext),
                Direction::Left | Direction::Right => {}
            }
        }
        return unmodified(direction.into());
    }
    match event.key.as_str() {
        "Enter" | " " => unmodified(Action::Accept),
        "Escape" | "Backspace" | "BrowserBack" => Some(Action::Back),
        "Tab" => Some(if event.shift_key {
            Action::Lb
        } else {
            Action::Rb
        }),
        "[" => Some(Action::Lb),
        "]" => Some(Action::Rb),
        "q" | "Q" => unmodified(Action::Lb),
        "e" | "E" => unmodified(Action::Rb),
        "PageUp" => Some(Action::Lt),
        "PageDown" => Some(Action::Rt),
        "f" | "F" => {
            if event.ctrl_key {
                Some(Action::Select)
            } else {
                unmodified(Action::X)
            }
        }
        "/" | "F3" => Some(Action::Select),
        "ContextMenu" => Some(Action::Y),
        "F10" => Some(Action::Start),
        "," => event.ctrl_key.then_some(Action::Start),
        "F1" => Some(Action::Select),
        _ => None,
    }
}

/// The direction a key pressed inside a single-line text input hands to the focus engine: ArrowUp/ArrowDown
/// without a modifier (design 6.2 "arrows move"; a single-line input has no use for them). Left/Right,
/// typing and Backspace stay with the input.
pub fn editable_leave_direction(event: &DomEvent) -> Option<Direction> {
    if event.has_modifier() {
        return None;
    }
    direction_key(&event.key).filter(|direction| direction.is_vertical())
}

/// The `<input>` types that take no typed text.
const NOT_TEXT_INPUT_TYPES: [&str; 8] = [
    "button", "checkbox", "radio", "range", "submit", "reset", "file", "color",
];

/// True for elements that take typed text; their keys belong to the element, not to the focus engine.
pub fn is_editable(target: &DomTarget) -> bool {
    if target.is_input() {
        return !NOT_TEXT_INPUT_TYPES.contains(&target.input_type.as_str());
    }
    // `editable` is the page's `isContentEditable` for everything that is neither an input nor a textarea.
    target.is_textarea() || target.editable
}

/// [`is_editable`] as a selector, for an element only the page can look at.
pub(super) fn editable_selector() -> String {
    let not_text: String = NOT_TEXT_INPUT_TYPES
        .iter()
        .map(|kind| format!(":not([type=\"{kind}\" i])"))
        .collect();
    format!("input{not_text}, textarea, [contenteditable]:not([contenteditable=\"false\" i])")
}

/// Leave a text input in the given direction: blur it and let the focus engine move. When nothing lies in
/// that direction (an empty search result grid) the engine's focus stays on the field and the input gets
/// the caret back, so the user is never stranded on a blurred field.
///
/// PORT-NOTE: the original looked at the outcome on the next macrotask; here the engine measures the page before it
/// moves, so the check waits for `spatial::idle()`.
pub fn leave_editable(input: NodeRef, direction: Direction) {
    let before = get_current_focus_key();
    input.blur();
    UI_STORE.set_input_method(InputMethod::Keyboard);
    dispatch_action(direction, ActionSource::Keyboard);
    rt::spawn_detached(async move {
        spatial::idle().await;
        if get_current_focus_key() != before {
            return;
        }
        let mut batch = Batch::new();
        let connected = batch.push(input, ops::is_connected());
        let active = batch.push(input, ops::is_active_element());
        let Some(answers) = batch.run().await else {
            return;
        };
        let stranded = answers.get(connected) == Some(true) && answers.get(active) != Some(true);
        if stranded && get_current_focus_key() == before {
            input.focus();
        }
    });
}

fn toggle_fullscreen() {
    rt::spawn_detached(async {
        let api = api();
        let toggled = match api.is_fullscreen().await {
            Ok(fullscreen) => api.set_fullscreen(!fullscreen).await,
            Err(err) => Err(err),
        };
        if let Err(err) = toggled {
            tracing::error!("[playout:keyboard] fullscreen toggle failed: {err}");
        }
    });
}

pub(super) fn on_key_down(event: &DomEvent) -> EventReply {
    if event.key == "F11" {
        // In PlayOut's own window the host may intercept F11 before the page sees it; this path serves every other case.
        toggle_fullscreen();
        return EventReply::PREVENT_DEFAULT;
    }
    if is_editable(&event.target) {
        // Up/Down leave a single-line input for the focus engine (textareas keep them for their lines);
        // Escape leaves the text field and returns control to the focus engine; everything else is typing.
        let direction = if event.target.is_input() {
            editable_leave_direction(event)
        } else {
            None
        };
        if let (Some(direction), Some(input)) = (direction, event.target.node()) {
            leave_editable(input, direction);
            return EventReply::PREVENT_DEFAULT;
        }
        if event.key == "Escape" {
            if let Some(field) = event.target.node() {
                field.blur();
            }
            return EventReply::PREVENT_DEFAULT;
        }
        return EventReply::NONE;
    }
    let Some(action) = action_for_key(event) else {
        return EventReply::NONE;
    };
    if event.repeat && action.direction().is_none() {
        return EventReply::NONE;
    }
    UI_STORE.set_input_method(InputMethod::Keyboard);
    dispatch_action(action, ActionSource::Keyboard);
    EventReply::PREVENT_DEFAULT
}

fn on_key_up(event: &DomEvent) {
    if is_editable(&event.target) {
        return;
    }
    if event.key == "Enter" || event.key == " " {
        release_enter();
    }
}

/// The window lost the focus (a game started, or another program came in front): a text field PlayOut was typing in
/// lets go of it. Otherwise Chromium gives that field the focus back when the window returns, and on a touchscreen PC
/// that asks Windows for its touch keyboard (Winhanced shows its own), which then pops up as a game closes. The focus
/// engine still marks the field; activating it focuses it again.
///
/// PORT-NOTE: the page finds out whether the active element takes text ([`editable_selector`]) in the same step that
/// blurs it, so nothing else can have become active in between.
pub fn on_window_blur_release_text() {
    NodeRef::active_element()
        .closest(&editable_selector())
        .blur();
}

/// Install the window key listeners (capture phase). Returns the stop function.
pub fn start_keyboard() -> Unsubscribe {
    let window = NodeRef::window();
    let off_down = listen_sync(window, "keydown", ListenOptions::CAPTURE, on_key_down);
    let off_up = listen(window, "keyup", ListenOptions::CAPTURE, on_key_up);
    let off_blur = listen(window, "blur", ListenOptions::DEFAULT, |_event| {
        on_window_blur_release_text()
    });
    Box::new(move || {
        off_down();
        off_up();
        off_blur();
    })
}
