//! The Edit sheet's Genres & Tags dropdown and the search box under it: the port of GenresTagsField.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::core::Task;
use dioxus::prelude::*;
use playout_shared::translate_vars;

use crate::components::menu_item::{Menu, MenuItem};
use crate::components::select_menu_placement::{place_select_menu, SelectMenuPlacement};
use crate::components::text_field::TextField;
use crate::cx;
use crate::dom::{self, use_node_ref, ListenOptions, NodeRef};
use crate::hooks::use_action_handlers::{
    use_action_handlers, use_action_handlers_on_layer, LayerContext,
};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{Check, ChevronDown, Search};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{set_focus, use_focusable, Direction, FocusContext, UseFocusableConfig};
use crate::lib::format::intl::{js_round, js_trim};
use crate::lib::genre_tag_picker::{
    genre_tag_rows, genre_tag_suggestions, genre_tag_summary, GenreTagLists, GenreTagRow,
};
use crate::portal::Portal;
use crate::react::{
    cleanup, set_if_changed, use_effect_with, use_layout_effect_with, use_mount, use_ref,
};
use crate::rt;
use crate::rt::spawn;

/// Gap kept between the dropdown and the window's right edge, in px at 1080p.
const EDGE_GAP_U: f64 = 8.0;

/// The Edit sheet's Genres & Tags field: a row showing what is ticked ("Action, RPG +3") that opens a checklist of the
/// Filters › Genre choices, then the game's genres and tags that are none ("Indie"), after a separator. The list is
/// Filters › Genre's sub-menu again: MenuItem rows with a tick, its own focus and action layer (portaled to the page's
/// end, as SelectField's popup, and placed the same way), A / Enter / a click toggles a row and leaves it open, B /
/// Escape / a click outside closes it and focus goes back to the field. Toggles change the form only; Save sends them
/// as the 'genres' / 'tags' edits.
#[component]
pub fn GenresTagsField(
    focus_key: String,
    /// The form's genres and tags as they stand (unsaved changes included).
    form: GenreTagLists,
    /// The values the sheet opened with and Reset goes back to (genre_tag_rows of lib/genre_tag_picker.rs).
    bases: Vec<GenreTagLists>,
    /// A row was pressed: the caller toggles it in its form (toggle_genre_tag), so quick presses each see the last.
    on_toggle: EventHandler<GenreTagRow>,
) -> Element {
    let t = use_t();
    let mut anchor = use_signal(|| None::<NodeRef>);
    // The field's element: made by the hook below, which takes the handler that needs it.
    let mut own_node = use_ref(|| None::<NodeRef>);
    let on_press = use_callback(move |_: ()| anchor.set(own_node.cloned()));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key.clone()),
        on_press: Some(on_press),
        ..Default::default()
    });
    own_node.set(Some(control.node));
    let summary = genre_tag_summary(&form, None);
    let open = anchor.read().is_some();
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: "control select gedit__tags",
            role: "button",
            "aria-haspopup": "listbox",
            "aria-expanded": if open { "true" } else { "false" },
            aria_label: t.tv(
                "gameDetail.edit.fields.genresTags.summary",
                translate_vars! { "summary" => &summary },
            ),
            ..control.props,
            div { class: "control__text",
                span { class: "control__label", "{summary}" }
            }
            span { class: "select__chevron", aria_hidden: "true", ChevronDown {} }
        }
        if let Some(anchor_node) = anchor() {
            GenresTagsMenu {
                anchor: anchor_node,
                focus_key: format!("{focus_key}:menu"),
                form,
                bases,
                on_toggle,
                on_close: move |_: ()| anchor.set(None),
            }
        }
    }
}

#[component]
fn GenresTagsMenu(
    anchor: NodeRef,
    focus_key: String,
    form: GenreTagLists,
    bases: Vec<GenreTagLists>,
    on_toggle: EventHandler<GenreTagRow>,
    on_close: EventHandler<()>,
) -> Element {
    let t = use_t();
    let rows = genre_tag_rows(&form, &bases);
    let (choices, others) = (rows.choices, rows.others);
    // Opens on the first ticked row (the list is long), else the first.
    let first = choices
        .iter()
        .chain(&others)
        .find(|row| row.checked)
        .or_else(|| choices.first());
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: first.map(|row| format!("{focus_key}:{}", row.id)),
        ..Default::default()
    });
    let on_back: ActionHandler = Rc::new(move |_action, _source| {
        on_close.call(());
        true
    });
    use_action_handlers_on_layer(
        &layer.layer_id,
        [(ButtonAction::Back, on_back)]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));
    // The separator counts as a row for the placement estimate.
    let count = choices.len() + others.len() + usize::from(!others.is_empty());
    // PORT-NOTE: the original measured the field while rendering. The page answers a moment later here, so the list is
    // laid out but transparent until its place is known (as SelectField's).
    let position = use_signal(|| None::<SelectMenuPlacement>);
    use_effect_with((anchor, count), move |&(anchor, count)| {
        let stop = keep_placed(anchor, count, position, false);
        cleanup(stop)
    });

    // A click on the backdrop closes; nothing reaches the sheet's own backdrop (events bubble through portals).
    let backdrop = use_node_ref();
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            on_close.call(())
        })
    });

    let row = |row: GenreTagRow| {
        let key = row.id.clone();
        rsx! {
            MenuItem {
                key: "{key}",
                focus_key: format!("{focus_key}:{}", row.id),
                label: row.label.clone(),
                selected: row.checked,
                trailing: row.checked.then(|| rsx! { Check { class: "select-menu__check" } }),
                on_press: move |_: ()| on_toggle.call(row.clone()),
            }
        }
    };
    let has_others = !others.is_empty();
    let choice_rows = choices.into_iter().map(&row);
    let other_rows = others.into_iter().map(&row);

    let position = position();
    let class = cx!(
        "select-menu",
        "gedit-tags-menu",
        position
            .is_some_and(|position| position.above)
            .then_some("select-menu--above")
    );
    let style = position.map_or_else(
        || "opacity: 0;".to_string(),
        |position| position.style.css(),
    );
    rsx! {
        Portal {
            div {
                "data-ref": "{backdrop}",
                class: "select-menu-backdrop",
                onclick: move |event: MouseEvent| event.stop_propagation(),
                FocusContext { value: focus_key.clone(),
                    div {
                        "data-ref": "{layer.node}",
                        class: "{class}",
                        style: "{style}",
                        role: "listbox",
                        aria_label: t.t("gameDetail.edit.fields.genresTags.label"),
                        "aria-multiselectable": "true",
                        "data-focus-key": "{focus_key}",
                        Menu {
                            {choice_rows}
                            if has_others {
                                div { class: "gedit-tags-menu__sep", role: "separator",
                                    {t.t("gameDetail.edit.fields.genresTags.alsoOnGame")}
                                }
                                {other_rows}
                            }
                        }
                    }
                }
            }
        }
    }
}

/// SelectField's placement, kept inside the window on the right too (the sheet sits at the window's right edge).
async fn place(anchor: NodeRef, count: usize) -> Option<SelectMenuPlacement> {
    let (placed, window) =
        futures::join!(place_select_menu(anchor, count, false), dom::window_info());
    let (mut placed, window) = (placed?, window?);
    let gap = EDGE_GAP_U * (window.inner_height / 1080.0);
    placed.style.max_width = js_round(window.inner_width - placed.style.left - gap).max(0.0);
    Some(placed)
}

/// Place a list of `count` rows at `anchor` now and as the window resizes (`scrolls`: also as anything scrolls), until
/// the returned function is called. The page answers later: only the newest measurement counts.
fn keep_placed(
    anchor: NodeRef,
    count: usize,
    position: Signal<Option<SelectMenuPlacement>>,
    scrolls: bool,
) -> impl FnOnce() + 'static {
    let pending: Rc<Cell<Option<Task>>> = Rc::new(Cell::new(None));
    let update: Rc<dyn Fn()> = {
        let pending = pending.clone();
        Rc::new(move || {
            let mut position = position;
            let task = rt::spawn_detached(async move {
                if let Some(placed) = place(anchor, count).await {
                    set_if_changed(&mut position, Some(placed));
                }
            });
            if let Some(previous) = pending.replace(Some(task)) {
                previous.cancel();
            }
        })
    };
    update();
    let off_resize = dom::listen(NodeRef::window(), "resize", ListenOptions::FRAME, {
        let update = update.clone();
        move |_event| update()
    });
    let off_scroll = scrolls.then(|| {
        dom::listen(
            NodeRef::window(),
            "scroll",
            ListenOptions::CAPTURE_FRAME,
            move |_event| update(),
        )
    });
    move || {
        off_resize();
        if let Some(off_scroll) = off_scroll {
            off_scroll();
        }
        if let Some(task) = pending.take() {
            task.cancel();
        }
    }
}

/// The search box under the Genres & Tags dropdown: typing lists up to 8 of the dropdown's names that hold the text and
/// the game does not have yet (genre_tag_suggestions of lib/genre_tag_picker.rs), in a SelectField-style list anchored
/// to the box (portaled above the sheet, placed like the dropdown). One pick per search: a click / tap, A on a
/// suggestion, or Enter in the box (the first one) adds it as ticking it in the dropdown would, then the box clears and
/// the list closes. Down from the box goes into the list, up from its first row back to the box, B / Escape closes it
/// (Escape typed in the box too), and Enter with the list closed opens it again instead of picking.
/// With the controller the box opens the on-screen keyboard, which shows the matches above its keys as one types
/// (OskSuggestions; A on one adds it and closes the keyboard); its Done shows the list under the box.
/// The list is no focus layer of its own: its rows sit in this container, so the sheet's other controls stay reachable
/// and the list closes once the focus leaves box and list.
#[component]
pub fn GenresTagsSearch(
    /// The search's focus container; the box is `{focus_key}:box`, a suggestion `{focus_key}:item:<row id>`.
    focus_key: String,
    form: GenreTagLists,
    bases: Vec<GenreTagLists>,
    /// A suggestion was picked: the very toggle the dropdown's rows call (it is not ticked, so it is added).
    on_add: EventHandler<GenreTagRow>,
) -> Element {
    let t = use_t();
    let mut query = use_signal(String::new);
    let mut open = use_signal(|| false);
    let box_key = format!("{focus_key}:box");
    let container = use_focusable(UseFocusableConfig {
        focus_key: Some(focus_key.clone()),
        track_children: Some(true),
        preferred_child_focus_key: Some(box_key.clone()),
        ..Default::default()
    });
    let node = container.node;
    let has_focused_child = container.has_focused_child;
    let suggestions = genre_tag_suggestions(&query.read(), &form, &bases, None);
    // Shown while the focus is on the box or a suggestion: it goes away when the focus moves to another control.
    let shown = open() && !js_trim(&query.read()).is_empty() && has_focused_child;

    let on_back: ActionHandler = {
        let box_key = box_key.clone();
        Rc::new(move |_action, _source| {
            let mut open = open;
            open.set(false);
            set_focus(&box_key);
            true
        })
    };
    use_action_handlers(
        [(ButtonAction::Back, on_back)]
            .into_iter()
            .collect::<ActionHandlers>(),
        Some(shown),
    );

    let pick = use_callback({
        let box_key = box_key.clone();
        move |row: GenreTagRow| {
            on_add.call(row);
            query.set(String::new());
            open.set(false);
            set_focus(&box_key);
        }
    });
    let change = {
        let box_key = box_key.clone();
        move |text: String| {
            query.set(text);
            open.set(true);
            // Typing in the box while the pointer's hover moved the focus elsewhere: the focus comes back to the box.
            if !has_focused_child {
                set_focus(&box_key);
            }
        }
    };
    // Enter typed in the box picks the first suggestion. The on-screen keyboard's Done (the box's DOM input is not
    // focused then) only shows the list, so the controller user sees what matched.
    let submit = {
        let form = form.clone();
        let bases = bases.clone();
        move |text: String| {
            let was_open = *open.peek();
            let first = genre_tag_suggestions(&text, &form, &bases, None)
                .into_iter()
                .next();
            // PORT-NOTE: `document.activeElement` is asked of the page, so the answer comes a moment later.
            spawn(async move {
                if !node.query("input").is_active_element().await {
                    return;
                }
                // The list was closed (B / Escape): Enter shows it again rather than adding a match the user cannot
                // see.
                if !was_open {
                    open.set(true);
                    return;
                }
                if let Some(first) = first {
                    pick.call(first);
                }
            });
        }
    };
    let on_box_arrow = {
        let first_key = suggestions
            .first()
            .map(|row| format!("{focus_key}:item:{}", row.id));
        move |direction: Direction| match &first_key {
            Some(first_key) if direction == Direction::Down && shown => {
                set_focus(first_key);
                false
            }
            _ => true,
        }
    };
    let count = suggestions.len();
    let on_item_arrow = {
        let box_key = box_key.clone();
        move |index: usize, direction: Direction| {
            if direction == Direction::Up && index == 0 {
                set_focus(&box_key);
                return false;
            }
            // Sideways and past the last row stay in the list.
            if matches!(direction, Direction::Left | Direction::Right) {
                return false;
            }
            !(direction == Direction::Down && index + 1 == count)
        }
    };
    let osk_extra = {
        let focus_key = format!("{focus_key}:osk");
        move |(draft, close): (String, EventHandler<()>)| {
            rsx! {
                OskSuggestions {
                    focus_key: focus_key.clone(),
                    suggestions: genre_tag_suggestions(&draft, &form, &bases, None),
                    hidden: js_trim(&draft).is_empty(),
                    on_pick: move |row: GenreTagRow| {
                        on_add.call(row);
                        query.set(String::new());
                        open.set(false);
                        close.call(());
                    },
                }
            }
        }
    };

    let list = shown.then(|| {
        let children = if suggestions.is_empty() {
            rsx! {
                div { class: "gedit-tags-search__empty", role: "status",
                    {t.t("gameDetail.edit.fields.genresTags.noMatch")}
                }
            }
        } else {
            let rows = suggestions.into_iter().enumerate().map(|(index, row)| {
                let key = row.id.clone();
                let on_item_arrow = on_item_arrow.clone();
                rsx! {
                    MenuItem {
                        key: "{key}",
                        focus_key: format!("{focus_key}:item:{}", row.id),
                        label: row.label.clone(),
                        on_press: move |_: ()| pick.call(row.clone()),
                        on_arrow_press: move |direction: Direction| on_item_arrow(index, direction),
                    }
                }
            });
            rsx! {
                Menu { {rows} }
            }
        };
        rsx! {
            SuggestionList {
                anchor: node,
                count,
                label: t.t("gameDetail.edit.fields.genresTags.suggestions"),
                {children}
            }
        }
    });

    rsx! {
        div { "data-ref": "{node}", class: "gedit-tags-search",
            FocusContext { value: focus_key.clone(),
                TextField {
                    focus_key: box_key,
                    icon: rsx! { Search {} },
                    aria_label: t.t("gameDetail.edit.fields.genresTags.search"),
                    osk_title: t.t("gameDetail.edit.fields.genresTags.search"),
                    placeholder: t.t("gameDetail.edit.fields.genresTags.searchPlaceholder"),
                    value: query(),
                    on_change: change,
                    on_submit: submit,
                    on_arrow_press: on_box_arrow,
                    on_escape: move |_: ()| open.set(false),
                    osk_extra,
                    clearable: true,
                }
                {list}
            }
        }
    }
}

/// The matches on the on-screen keyboard, between its preview strip and its keys, updated with every key: a row of
/// key-styled buttons (Up from the digits reaches them). The row keeps its height while empty so the keys stay put.
#[component]
fn OskSuggestions(
    focus_key: String,
    suggestions: Vec<GenreTagRow>,
    hidden: bool,
    on_pick: EventHandler<GenreTagRow>,
) -> Element {
    let t = use_t();
    let empty = suggestions.is_empty();
    rsx! {
        div {
            class: "gedit-tags-osk",
            role: "listbox",
            aria_label: t.t("gameDetail.edit.fields.genresTags.suggestions"),
            if !hidden {
                if empty {
                    div { class: "gedit-tags-search__empty", role: "status",
                        {t.t("gameDetail.edit.fields.genresTags.noMatch")}
                    }
                } else {
                    for row in suggestions {
                        OskSuggestion {
                            key: "{row.id}",
                            focus_key: format!("{focus_key}:{}", row.id),
                            label: row.label.clone(),
                            on_press: move |_: ()| on_pick.call(row.clone()),
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn OskSuggestion(focus_key: String, label: String, on_press: EventHandler<()>) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            role: "option",
            "aria-selected": "false",
            class: "osk__key gedit-tags-osk__item",
            ..control.props,
            "{label}"
        }
    }
}

/// The suggestions' popup: the dropdown's look and placement, kept in place while the sheet scrolls.
#[component]
fn SuggestionList(anchor: NodeRef, count: usize, label: String, children: Element) -> Element {
    // Placed before it shows, and again as the window resizes or the sheet scrolls.
    let position = use_signal(|| None::<SelectMenuPlacement>);
    use_layout_effect_with((anchor, count), move |&(anchor, count)| {
        let stop = keep_placed(anchor, count.max(1), position, true);
        cleanup(stop)
    });
    let Some(position) = position() else {
        return rsx! {};
    };
    let class = cx!(
        "select-menu",
        "gedit-tags-search__list",
        position.above.then_some("select-menu--above")
    );
    rsx! {
        Portal {
            div { class: "gedit-tags-search__layer",
                div {
                    class: "{class}",
                    style: position.style.css(),
                    role: "listbox",
                    aria_label: "{label}",
                    {children}
                }
            }
        }
    }
}
