use std::rc::Rc;

use dioxus::prelude::*;

use crate::cx;
use crate::hooks::use_action_handlers::{
    use_action_handlers, use_action_handlers_on_layer, LayerContext,
};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ArrowBigUp, Check, Delete, Space};
use crate::input::actions::{ActionHandlers, ButtonAction};
use crate::input::focus::{set_focus, use_focusable, FocusContext, UseFocusableConfig};
use crate::portal::Portal;
use crate::react::{use_latest, use_memo_with, use_mount};

use super::modal::action_handler;

#[derive(Props, Clone, PartialEq)]
pub struct OnScreenKeyboardProps {
    pub value: String,
    /// Every keystroke.
    pub on_change: EventHandler<String>,
    /// Done key / Start / Enter on the preview.
    pub on_done: EventHandler<String>,
    /// B / Escape (floating keyboard only; inline keyboards leave B to their modal).
    #[props(default)]
    pub on_cancel: Option<EventHandler<()>>,
    /// Label shown in the preview strip ('Search', 'Title').
    #[props(default)]
    pub title: Option<String>,
    #[props(default)]
    pub placeholder: Option<String>,
    /// inline = rendered where it is placed, as a plain focus container on the current layer (search overlay);
    /// default = floating bottom sheet portaled to the page's end with its own focus/action layer (text fields).
    #[props(default)]
    pub inline: bool,
    /// Container focus key (default 'osk'); keys are '{focus_key}:{key}'.
    #[props(default)]
    pub focus_key: Option<String>,
    /// Move focus onto the keyboard on mount (default: true when floating, false when inline).
    #[props(default)]
    pub auto_focus: Option<bool>,
    #[props(default)]
    pub class: Option<String>,
    /// Shown between the preview strip and the keys, inside the keyboard's focus layer (e.g. live suggestions).
    #[props(default)]
    pub extra: Option<Element>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyDef {
    Char(char),
    Shift,
    Symbols,
    Space,
    Backspace,
    Done,
}

const LETTER_ROWS: [&str; 4] = ["1234567890", "qwertyuiop", "asdfghjkl'", "zxcvbnm,.-"];

const SYMBOL_ROWS: [&str; 4] = ["1234567890", "!@#$%^&*()", "_+=/\\:;\"[]", "{}<>?|~`,."];

/// The key the keyboard opens on.
const FIRST_KEY: KeyDef = KeyDef::Char('q');

fn key_id(key: KeyDef) -> String {
    match key {
        // Every key's character is ASCII, so its code point is what `charCodeAt(0)` gave.
        KeyDef::Char(char) => format!("c{}", u32::from(char)),
        KeyDef::Shift => "shift".to_string(),
        KeyDef::Symbols => "symbols".to_string(),
        KeyDef::Space => "space".to_string(),
        KeyDef::Backspace => "backspace".to_string(),
        KeyDef::Done => "done".to_string(),
    }
}

fn key_rows(symbols: bool) -> Vec<Vec<KeyDef>> {
    let [digits, r1, r2, r3] = if symbols { SYMBOL_ROWS } else { LETTER_ROWS };
    let chars = |list: &str| -> Vec<KeyDef> { list.chars().map(KeyDef::Char).collect() };
    let mut last = vec![KeyDef::Shift];
    last.extend(chars(r3));
    last.push(KeyDef::Backspace);
    vec![
        chars(digits),
        chars(r1),
        chars(r2),
        last,
        vec![KeyDef::Symbols, KeyDef::Space, KeyDef::Done],
    ]
}

/// QWERTY grid (digits, three letter rows, shift/symbols/space/backspace/done); every key is focusable.
#[component]
pub fn OnScreenKeyboard(props: OnScreenKeyboardProps) -> Element {
    if props.inline {
        return rsx! {
            InlineKeyboard { ..props }
        };
    }
    rsx! {
        Portal {
            FloatingKeyboard { ..props }
        }
    }
}

#[component]
fn FloatingKeyboard(props: OnScreenKeyboardProps) -> Element {
    let t = use_t();
    let focus_key = props.focus_key.clone().unwrap_or_else(|| "osk".to_string());
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(format!("{focus_key}:{}", key_id(FIRST_KEY))),
        focus_on_mount: Some(props.auto_focus != Some(false)),
        ..Default::default()
    });
    let board = use_keyboard_state(&props);
    let latest_cancel = use_latest(props.on_cancel);
    use_action_handlers_on_layer(
        &layer.layer_id,
        [
            (
                ButtonAction::Back,
                action_handler(move || {
                    let on_cancel = latest_cancel.cloned();
                    if let Some(on_cancel) = on_cancel {
                        on_cancel.call(());
                    }
                }),
            ),
            (
                ButtonAction::X,
                action_handler(move || board.backspace.call(())),
            ),
            (
                ButtonAction::Y,
                action_handler(move || board.space.call(())),
            ),
            (
                ButtonAction::Start,
                action_handler(move || board.done.call(())),
            ),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));
    let label = props
        .title
        .clone()
        .unwrap_or_else(|| t.t("components.keyboard.label"));
    let class = cx!("osk", props.class);
    rsx! {
        FocusContext { value: focus_key.clone(),
            div {
                "data-ref": "{layer.node}",
                class: "{class}",
                role: "group",
                aria_label: "{label}",
                KeyboardBody {
                    focus_key,
                    board,
                    title: props.title,
                    placeholder: props.placeholder,
                    value: props.value,
                    extra: props.extra,
                }
            }
        }
    }
}

#[component]
fn InlineKeyboard(props: OnScreenKeyboardProps) -> Element {
    let t = use_t();
    let focus_key = props.focus_key.clone().unwrap_or_else(|| "osk".to_string());
    let first_key = format!("{focus_key}:{}", key_id(FIRST_KEY));
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(focus_key.clone()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        // Entering the keyboard from its modal lands on 'q' instead of whichever key measures nearest.
        preferred_child_focus_key: Some(first_key.clone()),
        ..Default::default()
    });
    let board = use_keyboard_state(&props);
    use_action_handlers(
        [
            (
                ButtonAction::X,
                action_handler(move || board.backspace.call(())),
            ),
            (
                ButtonAction::Y,
                action_handler(move || board.space.call(())),
            ),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    let auto_focus = props.auto_focus == Some(true);
    // on mount only
    use_mount(move || {
        if auto_focus {
            set_focus(&first_key);
        }
    });
    let label = props
        .title
        .clone()
        .unwrap_or_else(|| t.t("components.keyboard.label"));
    let class = cx!("osk", "osk--inline", props.class);
    rsx! {
        FocusContext { value: focus_key.clone(),
            div {
                "data-ref": "{focusable.node}",
                class: "{class}",
                role: "group",
                aria_label: "{label}",
                KeyboardBody {
                    focus_key,
                    board,
                    title: props.title,
                    placeholder: props.placeholder,
                    value: props.value,
                    extra: props.extra,
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct KeyboardState {
    shift: bool,
    symbols: bool,
    press: Callback<KeyDef>,
    backspace: Callback<()>,
    space: Callback<()>,
    done: Callback<()>,
}

/// `current.slice(0, -1)`.
///
/// PORT-NOTE: the original cut one UTF-16 unit, which left half of a character outside the BMP (an emoji pasted into
/// the field); a Rust string cannot hold that, so the whole character goes.
fn without_last(current: &str) -> String {
    let mut shorter = current.to_string();
    shorter.pop();
    shorter
}

fn use_keyboard_state(props: &OnScreenKeyboardProps) -> KeyboardState {
    let mut shift = use_signal(|| false);
    let mut symbols = use_signal(|| false);
    let latest = use_latest((props.value.clone(), props.on_change, props.on_done));

    let backspace = use_callback(move |_: ()| {
        let (current, on_change, _) = latest.cloned();
        if !current.is_empty() {
            on_change.call(without_last(&current));
        }
    });
    let space = use_callback(move |_: ()| {
        let (current, on_change, _) = latest.cloned();
        on_change.call(format!("{current} "));
    });
    let done = use_callback(move |_: ()| {
        let (current, _, on_done) = latest.cloned();
        on_done.call(current);
    });
    let press = use_callback(move |key: KeyDef| match key {
        KeyDef::Char(char) => {
            let shifted = *shift.peek();
            let char = if shifted {
                char.to_ascii_uppercase()
            } else {
                char
            };
            let (current, on_change, _) = latest.cloned();
            on_change.call(format!("{current}{char}"));
            if shifted {
                shift.set(false);
            }
        }
        KeyDef::Shift => shift.toggle(),
        KeyDef::Symbols => symbols.toggle(),
        KeyDef::Space => space.call(()),
        KeyDef::Backspace => backspace.call(()),
        KeyDef::Done => done.call(()),
    });

    KeyboardState {
        shift: shift(),
        symbols: symbols(),
        press,
        backspace,
        space,
        done,
    }
}

#[component]
fn KeyboardBody(
    focus_key: String,
    board: KeyboardState,
    title: Option<String>,
    placeholder: Option<String>,
    value: String,
    extra: Option<Element>,
) -> Element {
    let rows = use_memo_with(board.symbols, |symbols| Rc::new(key_rows(*symbols)));
    let title = title.filter(|title| !title.is_empty());
    let placeholder = placeholder.unwrap_or_default();
    rsx! {
        div { class: "osk__preview", aria_live: "polite",
            if let Some(title) = title {
                span { class: "osk__preview-label", "{title}" }
            }
            span { class: "osk__preview-text", "data-placeholder": "{placeholder}", "{value}" }
            span { class: "osk__caret", aria_hidden: "true" }
        }
        {extra}
        div { class: "osk__rows",
            for (index , row) in rows.iter().enumerate() {
                div { key: "{index}", class: "osk__row",
                    for def in row.iter().copied() {
                        Key {
                            key: "{key_id(def)}",
                            focus_key: format!("{focus_key}:{}", key_id(def)),
                            def,
                            board,
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Key(focus_key: String, def: KeyDef, board: KeyboardState) -> Element {
    let t = use_t();
    let on_press = use_callback(move |_: ()| board.press.call(def));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        ..Default::default()
    });
    let (label, modifier, content): (String, String, Element) = match def {
        KeyDef::Char(char) => {
            let label = if board.shift {
                char.to_ascii_uppercase()
            } else {
                char
            }
            .to_string();
            (label.clone(), String::new(), rsx! { "{label}" })
        }
        KeyDef::Shift => (
            t.t("components.keyboard.shift"),
            cx!("osk__key--wide", board.shift.then_some("osk__key--active")),
            rsx! {
                ArrowBigUp { style: if board.shift { "fill: currentColor;" } else { "fill: none;" } }
            },
        ),
        KeyDef::Symbols => (
            if board.symbols {
                t.t("components.keyboard.letters")
            } else {
                t.t("components.keyboard.symbols")
            },
            cx!(
                "osk__key--wide",
                board.symbols.then_some("osk__key--active")
            ),
            if board.symbols {
                rsx! { "abc" }
            } else {
                rsx! { "&123" }
            },
        ),
        KeyDef::Space => (
            t.t("components.keyboard.space"),
            "osk__key--space".to_string(),
            rsx! { Space {} },
        ),
        KeyDef::Backspace => (
            t.t("components.keyboard.backspace"),
            "osk__key--wide".to_string(),
            rsx! { Delete {} },
        ),
        KeyDef::Done => {
            let label = t.t("components.keyboard.done");
            (
                label.clone(),
                "osk__key--wide osk__key--accent".to_string(),
                rsx! {
                    Check {}
                    span { "{label}" }
                },
            )
        }
    };
    let class = cx!("osk__key", modifier);
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "{class}",
            aria_label: "{label}",
            ..control.props,
            {content}
        }
    }
}

// PORT-NOTE: OnScreenKeyboard.tsx has no test file; these check its key grid and focus keys.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_an_id_of_its_own() {
        for symbols in [false, true] {
            let rows = key_rows(symbols);
            assert_eq!(
                rows.iter().map(Vec::len).collect::<Vec<_>>(),
                [10, 10, 10, 12, 3]
            );
            let mut ids: Vec<String> = rows.iter().flatten().map(|key| key_id(*key)).collect();
            let count = ids.len();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), count);
        }
        assert_eq!(key_id(FIRST_KEY), "c113");
    }

    #[test]
    fn backspace_takes_the_last_character() {
        assert_eq!(without_last("Zelda"), "Zeld");
        assert_eq!(without_last("é"), "");
    }
}
