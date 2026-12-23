//! The dialog that makes one of the user's own filters or edits it: the port of CustomFilterDialog.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::custom_filters::{
    filter_name_problem, CustomFilterIcon, FilterNameProblem, MAX_CUSTOM_FILTER_NAME,
};
use playout_shared::translate_vars;

use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::text_field::TextField;
use crate::cx;
use crate::dom::use_node_ref;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::use_t;
use crate::icons::{Check, Plus};
use crate::lib::custom_filter_icons::CUSTOM_FILTER_ICON_COMPONENTS;
use crate::lib::filter_colors::CUSTOM_FILTER_COLORS;
use crate::lib::format::intl::{is_js_whitespace, js_slice_to};
use crate::lib::library::display_title;
use crate::lib::streaming::find_game;
use crate::react::*;
use crate::rt;
use crate::state::custom_filters::{
    create_custom_filter, edit_custom_filter, name_problem_text, use_custom_filters,
    EditCustomFilterOptions,
};
use crate::state::library::use_library_store;
use crate::state::streaming::use_streaming_store;
/// Where the dialog's focus starts; the same type the ui store's `Modal::CustomFilter` carries.
pub use crate::state::ui::CustomFilterFocus;

const KEY: &str = "custom-filter";

fn key(part: &str) -> String {
    format!("{KEY}:{part}")
}

/// An icon's tile in the picker.
fn icon_key(icon: &str) -> String {
    key(&format!("icon:{icon}"))
}

#[derive(Props, Clone, PartialEq)]
pub struct CustomFilterDialogProps {
    /// Create a filter with this game in it (its options menu).
    #[props(default)]
    pub game_id: Option<String>,
    /// Rename this filter / change its icon (Filters > Custom).
    #[props(default)]
    pub filter_id: Option<String>,
    /// Where focus starts: the name (default) or the icon picker.
    #[props(default)]
    pub focus: CustomFilterFocus,
    pub on_close: EventHandler<()>,
}

/// Create a filter (a game's options menu) or edit one (Filters > Custom's Rename / Change icon): a name (the on-screen
/// keyboard with a controller; trimmed, at most MAX_CUSTOM_FILTER_NAME characters, not another filter's) and an icon
/// from the curated grid, each in its colour. Create stays off until both are chosen; the filter is saved with the game
/// in it and a toast confirms.
#[component]
pub fn CustomFilterDialog(props: CustomFilterDialogProps) -> Element {
    let CustomFilterDialogProps {
        game_id,
        filter_id,
        focus,
        on_close,
    } = props;
    // An empty id is no id, as in the original's truthiness checks.
    let game_id = game_id.filter(|id| !id.is_empty());
    let filter_id = filter_id.filter(|id| !id.is_empty());
    let t = use_t();
    // The filter being written lives only on this page: it is kept while the dialog is open.
    use_park_hold(None);
    let filters = use_custom_filters();
    let editing = filter_id
        .as_deref()
        .and_then(|id| filters.iter().find(|f| f.id == id).cloned());
    let by_id = use_library_store(|s| s.by_id.clone());
    // A paired host's game (Streaming) is not in the library store.
    let remote = use_streaming_store(|s| s.remote.clone());
    let game = game_id
        .as_deref()
        .and_then(|id| find_game(id, &by_id, remote.as_deref()));
    let mut name = use_signal(|| {
        editing
            .as_ref()
            .map(|filter| filter.name.clone())
            .unwrap_or_default()
    });
    let mut icon = use_signal(|| editing.as_ref().map(|filter| filter.icon.clone()));
    let mut busy = use_signal(|| false);
    // The filter went away while its dialog was open (deleted elsewhere): nothing left to edit.
    let gone = filter_id.is_some() && editing.is_none();
    use_effect_with(gone, move |gone| {
        if *gone {
            on_close.call(());
        }
    });
    let typed = name();
    let picked = icon();
    // While it is being saved the name is not checked again: the settings store holds the new filter before the save
    // resolves, and its own name would read as taken.
    let problem = if busy() {
        None
    } else {
        filter_name_problem(&typed, &filters, filter_id.as_deref())
    };
    let ready = problem.is_none() && picked.is_some() && !busy();
    // Set at once (`ready` only changes with a render): a double click, or Enter and a click together, saves once.
    let mut submitting = use_ref(|| false);
    // The name's problem is said once something was typed (an empty name only keeps Create off).
    let shown_problem = problem
        .filter(|problem| *problem != FilterNameProblem::Empty)
        .map(name_problem_text);
    // Not a `use_ref`: it is read after the dialog may be gone, and the component's own values go with it.
    let mounted = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let mounted = mounted.clone();
        move || mounted.set(false)
    });
    let latest_close = use_latest(on_close);

    let submit = {
        let editing_id = editing.as_ref().map(|filter| filter.id.clone());
        let name = typed.clone();
        let picked = picked.clone();
        move |_: ()| {
            let Some(icon) = picked.clone() else { return };
            if !ready || submitting() {
                return;
            }
            submitting.set(true);
            busy.set(true);
            let editing_id = editing_id.clone();
            let name = name.clone();
            let game_id = game_id.clone();
            let mounted = mounted.clone();
            // Detached: a save goes on (and its toast comes) when the dialog is closed meanwhile.
            rt::spawn_detached(async move {
                let ok = match editing_id {
                    Some(id) => {
                        edit_custom_filter(
                            &id,
                            EditCustomFilterOptions {
                                name: Some(name),
                                icon: Some(icon),
                            },
                        )
                        .await
                    }
                    None => create_custom_filter(&name, &icon, game_id.as_deref())
                        .await
                        .is_some(),
                };
                // PORT-NOTE: the original called onClose even after the unmount, when there was nothing left to close;
                // here the handler (and the signals) of a dialog that is gone cannot be used.
                if !mounted.get() {
                    return;
                }
                if ok {
                    let on_close = latest_close.cloned();
                    on_close.call(());
                } else {
                    submitting.set(false);
                    busy.set(false);
                }
            });
        }
    };

    // PORT-NOTE: React put the field's text back to `value` after every change. Here a change that leaves the name as
    // it was (a character past the limit, a leading space) renders nothing new, so the page's field is told itself.
    let form = use_node_ref();
    let mut set_name = move |value: String| {
        let limited = limit_name(&value);
        if limited != value {
            form.query(".textfield__input").set_value(limited);
        }
        name.set(limited.to_string());
    };

    let is_editing = editing.is_some();
    let title = if is_editing {
        t.t("customFilter.editTitle")
    } else {
        t.t("customFilter.createTitle")
    };
    let subtitle = match (&editing, &game) {
        (Some(editing), _) => Some(editing.name.clone()),
        (None, Some(game)) => Some(t.tv(
            "customFilter.createSubtitle",
            translate_vars! { "title" => display_title(game) },
        )),
        (None, None) => None,
    };
    let preferred = match picked.as_deref() {
        Some(icon) if focus == CustomFilterFocus::Icon && !icon.is_empty() => icon_key(icon),
        _ => key("name"),
    };
    let ok_icon = if is_editing {
        rsx! { Check {} }
    } else {
        rsx! { Plus {} }
    };
    let ok_label = if is_editing {
        t.t("customFilter.save")
    } else {
        t.t("customFilter.create")
    };
    let has_problem = shown_problem.is_some();
    let note = shown_problem.unwrap_or_else(|| {
        t.tv(
            "customFilter.nameHint",
            // `name.length`: UTF-16 units, what the limit counts.
            translate_vars! {
                "count" => typed.encode_utf16().count(),
                "max" => MAX_CUSTOM_FILTER_NAME,
            },
        )
    });

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            focus_key: KEY,
            preferred_child_focus_key: preferred,
            title: title.clone(),
            subtitle,
            on_close,
            aria_label: title,
            class: "custom-filter-dialog",
            footer: rsx! {
                Button {
                    focus_key: key("cancel"),
                    variant: ButtonVariant::Ghost,
                    on_press: on_close,
                    {t.t("customFilter.cancel")}
                }
                Button {
                    focus_key: key("ok"),
                    variant: ButtonVariant::Primary,
                    icon: ok_icon,
                    disabled: !ready,
                    on_press: submit,
                    "{ok_label}"
                }
            },
            div { "data-ref": "{form}", class: "custom-filter",
                TextField {
                    focus_key: key("name"),
                    label: t.t("customFilter.name"),
                    placeholder: t.t("customFilter.namePlaceholder"),
                    osk_title: t.t("customFilter.nameOsk"),
                    value: typed,
                    on_change: set_name,
                    on_submit: move |value: String| set_name(value),
                }
                p {
                    class: cx!(
                        "custom-filter__note",
                        has_problem.then_some("custom-filter__note--problem")
                    ),
                    role: has_problem.then_some("alert"),
                    "{note}"
                }
                div { class: "custom-filter__label", id: key("icons-label"),
                    {t.t("customFilter.icon")}
                }
                div {
                    class: "custom-filter__icons",
                    role: "radiogroup",
                    aria_labelledby: key("icons-label"),
                    for id in CustomFilterIcon::ALL {
                        IconTile {
                            key: "{id}",
                            icon: id,
                            selected: picked.as_deref() == Some(id.as_str()),
                            on_pick: move |_: ()| icon.set(Some(id.as_str().to_string())),
                        }
                    }
                }
            }
        }
    }
}

/// A name as typed, within the limit: leading spaces dropped first (they would use up characters the name never keeps),
/// so the counter, which shows this length, and the limit agree.
fn limit_name(value: &str) -> &str {
    js_slice_to(
        value.trim_start_matches(is_js_whitespace),
        MAX_CUSTOM_FILTER_NAME,
    )
}

/// One icon of the picker, in its colour; picked: a ring and a tick.
#[component]
fn IconTile(icon: CustomFilterIcon, selected: bool, on_pick: EventHandler<()>) -> Element {
    let t = use_t();
    let id = icon.as_str();
    let Icon = CUSTOM_FILTER_ICON_COMPONENTS[id];
    let color = CUSTOM_FILTER_COLORS[id];
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(icon_key(id)),
        on_press: Some(on_pick),
        ..Default::default()
    });
    let label = t.t(&format!("customFilter.icons.{id}"));
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            role: "radio",
            aria_checked: "{selected}",
            aria_label: "{label}",
            title: "{label}",
            class: cx!(
                "custom-filter__icon",
                selected.then_some("custom-filter__icon--selected")
            ),
            "data-icon": id,
            ..control.props,
            Icon { style: "color: {color};", aria_hidden: "true" }
            if selected {
                Check { class: "custom-filter__tick", aria_hidden: "true" }
            }
        }
    }
}
