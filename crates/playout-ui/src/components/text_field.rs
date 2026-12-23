//! The focusable text input: the port of TextField.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::api::client::api;
use crate::components::on_screen_keyboard::OnScreenKeyboard;
use crate::cx;
use crate::dom::use_node_ref;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::X;
use crate::input::focus::{ArrowPressHandler, Direction, FocusDetails};
use crate::input::keyboard::leave_editable;
use crate::react::*;
use crate::rt;
use crate::state::ui::{InputMethod, UI_STORE};

/// `TextFieldProps.size`: lg = 76u tall with row-title text (search overlay).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TextFieldSize {
    #[default]
    Md,
    Lg,
}

impl TextFieldSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            TextFieldSize::Md => "md",
            TextFieldSize::Lg => "lg",
        }
    }
}

/// `TextFieldProps.type`: the input's `type`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TextFieldType {
    #[default]
    Text,
    Password,
    Url,
    Search,
}

impl TextFieldType {
    pub const fn as_str(self) -> &'static str {
        match self {
            TextFieldType::Text => "text",
            TextFieldType::Password => "password",
            TextFieldType::Url => "url",
            TextFieldType::Search => "search",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct TextFieldProps {
    #[props(default, into)]
    pub label: Option<String>,
    #[props(into)]
    pub value: String,
    pub on_change: EventHandler<String>,
    /// Enter in the input, or Done on the on-screen keyboard.
    #[props(default)]
    pub on_submit: Option<EventHandler<String>>,
    #[props(default, into)]
    pub placeholder: Option<String>,
    /// 24u glyph left of the input (e.g. `Search {}`).
    #[props(default)]
    pub icon: Option<Element>,
    #[props(default)]
    pub size: TextFieldSize,
    #[props(default)]
    pub r#type: TextFieldType,
    /// Show an X button that clears the value.
    #[props(default)]
    pub clearable: bool,
    /// Title shown on the on-screen keyboard's preview strip (defaults to label).
    #[props(default, into)]
    pub osk_title: Option<String>,
    #[props(default, into)]
    pub focus_key: Option<String>,
    /// Arrow press while the field has focus; return false to keep the focus engine from moving.
    #[props(default)]
    pub on_arrow_press: Option<Callback<Direction, bool>>,
    #[props(default)]
    pub disabled: bool,
    /// Several lines (a `<textarea>` of `rows` lines): Enter starts a new line and Ctrl+Enter submits; Up/Down move
    /// between its lines (Escape leaves it).
    #[props(default)]
    pub multiline: bool,
    #[props(default = 4)]
    pub rows: u32,
    /// Give the DOM input focus on mount (mouse/keyboard users can type straight away).
    #[props(default)]
    pub auto_focus: bool,
    #[props(default, into)]
    pub class: Option<String>,
    /// `'aria-label'`.
    #[props(default, into)]
    pub aria_label: Option<String>,
    /// Escape typed in the DOM input (input/keyboard.rs then leaves the field as usual).
    #[props(default)]
    pub on_escape: Option<EventHandler<()>>,
    /// Extra content on the on-screen keyboard, between its preview and its keys, given the text typed so far (every
    /// keystroke) and a close() that shuts the keyboard without Done (the focus goes back to the field).
    #[props(default)]
    pub osk_extra: Option<Callback<(String, EventHandler<()>), Element>>,
}

/// The props the callbacks read when they run (the `latest` ref).
#[derive(Clone)]
struct Latest {
    value: String,
    on_change: EventHandler<String>,
    on_submit: Option<EventHandler<String>>,
    on_escape: Option<EventHandler<()>>,
}

fn show_touch_keyboard() {
    rt::spawn_detached(async {
        if let Err(err) = api().show_touch_keyboard().await {
            tracing::warn!("[playout:textfield] showTouchKeyboard failed: {err}");
        }
    });
}

/// Focusable text input. Activating it (A / Enter / click / tap) opens the on-screen keyboard when the
/// gamepad is the input method, shows the Windows touch keyboard on touch (`show_touch_keyboard`) and
/// otherwise focuses the DOM input. While the DOM input has focus, keys belong to it; Escape returns to
/// the focus engine and ArrowUp/ArrowDown leave the field in that direction (input/keyboard.rs). Enter
/// calls on_submit, or, without one (Search), leaves the field downwards towards the content below.
#[component]
pub fn TextField(props: TextFieldProps) -> Element {
    let TextFieldProps {
        disabled,
        multiline,
        auto_focus,
        rows,
        ..
    } = props;
    let value = props.value;
    let t = use_t();
    let input = use_node_ref();
    let mut osk_open = use_signal(|| false);
    let mut draft = use_signal(|| value.clone());
    let latest = use_latest(Latest {
        value: value.clone(),
        on_change: props.on_change,
        on_submit: props.on_submit,
        on_escape: props.on_escape,
    });
    // PORT-NOTE: a key event does not carry its field's text (`event.currentTarget.value`). The field shows `value`
    // after a render and what was typed since, which is what this keeps.
    let mut field_text = use_latest(value.clone());

    let activate = use_callback(move |_: ()| {
        if disabled {
            return;
        }
        let method = UI_STORE.with(|s| s.input_method);
        if method == InputMethod::Gamepad {
            let value = latest.read().value.clone();
            draft.set(value);
            osk_open.set(true);
            return;
        }
        input.focus();
        if method == InputMethod::Touch {
            show_touch_keyboard();
        }
    });

    let control = use_focusable_control(FocusableControlOptions {
        focus_key: props.focus_key,
        disabled: Some(disabled),
        on_press: Some(activate),
        on_arrow_press: props.on_arrow_press.map(|on_arrow_press| {
            let handler: ArrowPressHandler =
                Rc::new(move |direction, _details| on_arrow_press.call(direction));
            handler
        }),
        ..Default::default()
    });
    let focus_self = control.focus_self;

    // On mount only.
    use_mount(move || {
        if auto_focus && !disabled {
            focus_self.call(FocusDetails::default());
            input.focus();
        }
    });

    let on_input_change = use_callback(move |event: FormEvent| {
        let text = event.value();
        field_text.set(text.clone());
        let on_change = latest.read().on_change;
        on_change.call(text);
    });
    let on_input_key_down = use_callback(move |event: KeyboardEvent| {
        let Latest {
            on_submit,
            on_escape,
            ..
        } = latest.cloned();
        match event.key() {
            Key::Escape => {
                if let Some(on_escape) = on_escape {
                    on_escape.call(());
                }
            }
            // A textarea keeps Enter for its new lines; Ctrl+Enter submits it.
            Key::Enter if multiline && !event.modifiers().ctrl() => {}
            Key::Enter => {
                event.prevent_default();
                match on_submit {
                    Some(on_submit) => on_submit.call(field_text.cloned()),
                    // No submit handler (Search): Enter behaves like ArrowDown and hands focus to the first result.
                    None => leave_editable(input, Direction::Down),
                }
            }
            _ => {}
        }
    });
    // A click inside the input must not re-run activate() through the wrapper (it would steal nothing, but
    // the touch keyboard call is only wanted once); focusing the engine's node keeps both in sync.
    let on_input_click = use_callback(move |event: MouseEvent| {
        event.stop_propagation();
        let method = UI_STORE.with(|s| s.input_method);
        focus_self.call(FocusDetails::source(method.as_str()));
        if method == InputMethod::Touch {
            show_touch_keyboard();
        }
    });

    let on_clear = move |event: MouseEvent| {
        event.stop_propagation();
        let on_change = latest.read().on_change;
        on_change.call(String::new());
        input.focus();
    };

    let close_osk = use_callback(move |_: ()| {
        osk_open.set(false);
        focus_self.call(FocusDetails::default());
    });
    let on_osk_done = move |text: String| {
        let Latest {
            on_change,
            on_submit,
            ..
        } = latest.cloned();
        on_change.call(text.clone());
        if let Some(on_submit) = on_submit {
            on_submit.call(text);
        }
        close_osk.call(());
    };

    let placeholder = props.placeholder;
    let aria_label = props
        .aria_label
        .or_else(|| props.label.clone())
        .or_else(|| placeholder.clone());
    let osk_title = props.osk_title.or_else(|| props.label.clone());
    let label = props.label.filter(|label| !label.is_empty());
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!(
                "textfield",
                (props.size == TextFieldSize::Lg).then_some("textfield--lg"),
                multiline.then_some("textfield--multiline"),
                props.class
            ),
            ..control.props,
            if let Some(label) = label {
                span { class: "textfield__label", "{label}" }
            }
            div { class: "textfield__box",
                if let Some(icon) = props.icon {
                    span { class: "textfield__icon", {icon} }
                }
                if multiline {
                    textarea {
                        "data-ref": "{input}",
                        class: "textfield__input",
                        rows: "{rows}",
                        value: "{value}",
                        placeholder: placeholder.clone(),
                        disabled,
                        aria_label,
                        autocomplete: "off",
                        "autocorrect": "off",
                        spellcheck: "false",
                        oninput: on_input_change,
                        onkeydown: on_input_key_down,
                        onclick: on_input_click,
                    }
                } else {
                    input {
                        "data-ref": "{input}",
                        class: "textfield__input",
                        r#type: props.r#type.as_str(),
                        value: "{value}",
                        placeholder: placeholder.clone(),
                        disabled,
                        aria_label,
                        autocomplete: "off",
                        "autocorrect": "off",
                        spellcheck: "false",
                        oninput: on_input_change,
                        onkeydown: on_input_key_down,
                        onclick: on_input_click,
                    }
                }
                if props.clearable && !value.is_empty() {
                    button {
                        r#type: "button",
                        class: "textfield__clear select__arrow",
                        aria_label: t.t("components.textField.clear"),
                        tabindex: "-1",
                        onclick: on_clear,
                        X {}
                    }
                }
            }
            if osk_open() {
                OnScreenKeyboard {
                    value: draft(),
                    on_change: move |text: String| draft.set(text),
                    on_done: on_osk_done,
                    on_cancel: close_osk,
                    title: osk_title,
                    placeholder: placeholder.clone(),
                    focus_key: format!("{}:osk", control.focus_key),
                    extra: props.osk_extra.map(|extra| extra.call((draft(), close_osk))),
                }
            }
        }
    }
}
