//! A settings row for a folder or file path: the port of PathRow.tsx.

use dioxus::prelude::*;

use super::common::short_path;
use crate::components::button::{Button, ButtonVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::use_t;
use crate::icons::{FolderOpen, FolderPlus, X};

#[derive(Props, Clone, PartialEq)]
pub struct PathRowProps {
    #[props(into)]
    pub label: String,
    #[props(default, into)]
    pub description: Option<String>,
    /// 24u glyph left of the label.
    #[props(default)]
    pub icon: Option<Element>,
    /// Current path; `None` / empty shows `placeholder`.
    pub value: Option<String>,
    /// Text shown when no path is set ('Not set', 'Auto-detect').
    #[props(into)]
    pub placeholder: String,
    #[props(default, into)]
    pub choose_label: Option<String>,
    #[props(default, into)]
    pub clear_label: Option<String>,
    pub on_choose: EventHandler<()>,
    /// Shows a Generate button left of Choose (creates the folder instead of picking an existing one).
    #[props(default)]
    pub on_generate: Option<EventHandler<()>>,
    /// Generate is running: its button shows a spinner and is disabled.
    #[props(default)]
    pub generating: bool,
    /// Omit to hide the Clear button.
    #[props(default)]
    pub on_clear: Option<EventHandler<()>>,
    /// Whether Clear can be pressed; default: while a path is set.
    #[props(default)]
    pub clear_enabled: Option<bool>,
    /// Prefix of the two buttons' focus keys: '<base>:choose' / '<base>:clear'.
    #[props(into)]
    pub focus_key: String,
    #[props(default)]
    pub disabled: bool,
    /// Extra actions right of Clear (e.g. a Download link).
    #[props(default)]
    pub extra: Option<Element>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Settings row showing a folder/file path with Choose and Clear buttons.
#[component]
pub fn PathRow(props: PathRowProps) -> Element {
    let PathRowProps {
        label,
        description,
        icon,
        value,
        placeholder,
        choose_label,
        clear_label,
        on_choose,
        on_generate,
        generating,
        on_clear,
        clear_enabled,
        focus_key,
        disabled,
        extra,
        class,
    } = props;
    let t = use_t();
    let value = value.filter(|value| !value.is_empty());
    let has_value = value.is_some();
    let shown = value
        .as_deref()
        .map_or(placeholder, |value| short_path(value, None));
    let description = description.filter(|text| !text.is_empty());
    let generate_icon = if generating {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { FolderPlus {} }
    };
    rsx! {
        div { class: cx!("settings-row", class),
            if let Some(icon) = icon {
                span { class: "control__icon", {icon} }
            }
            div { class: "settings-row__text",
                span { class: "settings-row__label", "{label}" }
                span {
                    class: cx!("settings-row__value", (!has_value).then_some("settings-row__value--empty")),
                    title: value,
                    "{shown}"
                }
                if let Some(description) = description {
                    span { class: "settings-row__desc", "{description}" }
                }
            }
            div { class: "settings-row__actions",
                if let Some(on_generate) = on_generate {
                    Button {
                        focus_key: "{focus_key}:generate",
                        icon: generate_icon,
                        on_press: on_generate,
                        disabled: disabled || generating,
                        {t.t("settings.path.generate")}
                    }
                }
                Button {
                    focus_key: "{focus_key}:choose",
                    icon: rsx! { FolderOpen {} },
                    on_press: on_choose,
                    disabled,
                    {choose_label.unwrap_or_else(|| t.t("settings.path.choose"))}
                }
                if let Some(on_clear) = on_clear {
                    Button {
                        focus_key: "{focus_key}:clear",
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { X {} },
                        on_press: on_clear,
                        disabled: disabled || !clear_enabled.unwrap_or(has_value),
                        {clear_label.unwrap_or_else(|| t.t("settings.path.clear"))}
                    }
                }
                {extra}
            }
        }
    }
}
