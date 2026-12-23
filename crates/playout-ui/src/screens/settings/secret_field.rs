//! A settings text field for a key or password: the port of SecretField.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use crate::components::icon_button::IconButton;
use crate::components::text_field::{TextField, TextFieldType};
use crate::i18n::use_t;
use crate::icons::{Eye, EyeOff};
use crate::input::focus::Direction;
use crate::react::*;

#[derive(Props, Clone, PartialEq)]
pub struct SecretFieldProps {
    #[props(into)]
    pub label: String,
    /// Persisted value; the field keeps a draft so typing stays responsive while saves are debounced.
    pub value: String,
    pub on_change: EventHandler<String>,
    #[props(default, into)]
    pub placeholder: Option<String>,
    /// Prefix of the focus keys: '<focus_key>' (field) and '<focus_key>:reveal'.
    #[props(into)]
    pub focus_key: String,
    /// Plain text (user names, ids) instead of a masked value.
    #[props(default)]
    pub plain: bool,
    /// Arrow press on the field (not the show/hide button); return false to keep focus from moving.
    #[props(default)]
    pub on_arrow_press: Option<Callback<Direction, bool>>,
}

/// The text in the field, and the stored value it was typed over.
#[derive(Clone, PartialEq)]
struct Draft {
    text: String,
    adopted: String,
}

impl Draft {
    fn of(value: &str) -> Self {
        Self {
            text: value.to_string(),
            adopted: value.to_string(),
        }
    }
}

/// Masked settings text field with a show/hide button.
#[component]
pub fn SecretField(props: SecretFieldProps) -> Element {
    let SecretFieldProps {
        label,
        value,
        on_change,
        placeholder,
        focus_key,
        plain,
        on_arrow_press,
    } = props;
    let t = use_t();
    let mut draft = use_signal(|| Draft::of(&value));
    let mut revealed = use_signal(|| plain);
    // Adopt the stored value when it changes underneath us (a failed save rolling back, another screen).
    // PORT-NOTE: the original set the state while rendering. Here this render already shows the stored value, and the
    // effect after it drops the old draft.
    let shown = {
        let draft = draft.read();
        if draft.adopted == value {
            draft.text.clone()
        } else {
            value.clone()
        }
    };
    use_effect_with(value.clone(), move |value| {
        if draft.peek().adopted != *value {
            draft.set(Draft::of(value));
        }
    });
    let reveal_label = if revealed() {
        "settings.secret.hide"
    } else {
        "settings.secret.show"
    };
    let reveal_icon = if revealed() {
        rsx! { EyeOff {} }
    } else {
        rsx! { Eye {} }
    };

    rsx! {
        div { class: "secret",
            TextField {
                class: "secret__field",
                focus_key: "{focus_key}",
                on_arrow_press,
                label: "{label}",
                value: shown,
                placeholder: placeholder.unwrap_or_else(|| t.t("settings.secret.notSet")),
                r#type: if revealed() { TextFieldType::Text } else { TextFieldType::Password },
                clearable: true,
                osk_title: "{label}",
                on_change: move |next: String| {
                    draft.set(Draft {
                        text: next.clone(),
                        adopted: value.clone(),
                    });
                    on_change.call(next);
                },
            }
            if !plain {
                IconButton {
                    class: "secret__reveal",
                    focus_key: "{focus_key}:reveal",
                    icon: reveal_icon,
                    aria_label: t.tv(reveal_label, translate_vars! { "label" => &label }),
                    active: revealed(),
                    on_press: move |_| revealed.toggle(),
                }
            }
        }
    }
}
