//! The Library's tab strip: the tabs between the LB and RB glyphs, the Settings tab's gear left of them and "+" after
//! the last tab. The port of TabStrip.tsx.

use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;

use super::keys::{tab_focus_key, ADD_TAB_KEY, TABS_KEY};
use super::tab_scroll_bar::TabScrollBar;
use super::use_tab_scroll::{smooth_scrolls, use_strip_overflow, use_strip_scrolling};
use crate::components::settings_tab_icon::SettingsTabIcon;
use crate::cx;
use crate::dom::{
    self, css_escape, ops, use_node_ref, Batch, NodeRef, ScrollBehavior, ScrollLogicalPosition,
};
use crate::hooks::use_action_handlers::use_layer_id;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_scroll_into_view::ScrollIntoViewOptions;
use crate::i18n::use_t;
use crate::icons::Plus;
use crate::input::focus::{use_focusable, Direction, FocusContext, UseFocusableConfig};
use crate::lib::filter_choice_icons::tab_part_icon;
use crate::lib::h_scroll::{reveal_left, ScrollMetrics};
use crate::lib::library_tabs::{capped_tab_groups, tab_runs, TabNamePart, TabRun};
use crate::lib::library_view::{LibraryTab, LIBRARY_SETTINGS_TAB};
use crate::react::*;
use crate::rt::spawn;
use crate::state::custom_filters::use_custom_filters;

#[derive(Props, Clone, PartialEq)]
pub struct TabStripProps {
    pub tabs: Vec<LibraryTab>,
    #[props(into)]
    pub active: String,
    pub on_select: EventHandler<String>,
    /// The "+" after the last tab: adds a tab.
    pub on_add: EventHandler<()>,
    /// The Library is the shown screen: the right stick's left / right scrolls the tabs when they do not fit.
    #[props(default = true)]
    pub shown: bool,
    /// Settings > Library "Icons for tabs": a tab with filters shows its choices' icons (the Filters sub-menus' ones)
    /// instead of its name, which stays its tooltip and accessible name.
    #[props(default = false)]
    pub icons: bool,
    /// Down from a tab: return false to take it (the Settings tab sends it into its menu, past the Power button above
    /// the menu's right end); absent or true, the spatial navigation moves on its own.
    #[props(default)]
    pub on_down: Option<Callback<(), bool>>,
    /// Drawn right of the RB glyph, at the band's right end (the Power button).
    #[props(default)]
    pub trailing: Option<Element>,
}

const UNDERLINE_ON: &str = "library__tab-underline--on";
const UNDERLINE_SLIDE: &str = "library__tab-underline--slide";

/// The tab `id` in the strip (`strip.querySelector`).
fn tab_node(strip: NodeRef, id: &str) -> NodeRef {
    strip.query(&format!("[data-tab-id=\"{}\"]", css_escape(id)))
}

/// Put the underline under the active tab.
///
/// PORT-NOTE: read in one task of the page and written in the next; `measure` in [`TabStrip`] runs these in the order
/// they were asked for, so the newest one has the last word.
async fn place_underline(strip: NodeRef, line: NodeRef, active: String) {
    let tab = tab_node(strip, &active);
    let mut batch = Batch::new();
    let line_box = batch.push(line, ops::metrics());
    let tab_box = batch.push(tab, ops::metrics());
    let bubbles = batch.push(
        tab.query(".library__tab-choice, .library__tab-bubble"),
        ops::exists(),
    );
    let slides = batch.push(line, ops::has_class(UNDERLINE_SLIDE));
    let Some(done) = batch.run().await else {
        return;
    };
    let Some(line_box) = done.get(line_box) else {
        return;
    };
    // The Settings tab (its gear left of the LB glyph, outside the strip) shows it is active by its own look.
    let Some(tab_box) = done.get(tab_box) else {
        line.remove_class(UNDERLINE_ON);
        return;
    };
    // A tab drawn as bubbles ("Icons for tabs") shows it is the active one by its bubbles' blue outline instead.
    if done.get(bubbles).unwrap_or(false) {
        line.remove_class(UNDERLINE_ON);
        return;
    }
    let x = tab_box.offset_left + (tab_box.offset_width - line_box.offset_width) / 2.0;
    let mut batch = Batch::new();
    batch.push(line, ops::set_style("--x", Some(&format!("{x}px"))));
    batch.push(line, ops::add_class(&[UNDERLINE_ON]));
    if !done.get(slides).unwrap_or(false) {
        // Flush the first position before the transition is enabled, so it does not animate from x = 0.
        batch.push(line, ops::computed_styles(&["transform"]));
        batch.push(line, ops::add_class(&[UNDERLINE_SLIDE]));
    }
    batch.run_detached();
}

/// Scroll the tab `active` fully into view, clear of the strip's faded ends.
async fn reveal_tab(viewport_ref: NodeRef, strip_ref: NodeRef, active: String) {
    let mut batch = Batch::new();
    let viewport = batch.push(viewport_ref, ops::metrics());
    let strip = batch.push(strip_ref, ops::metrics());
    let tab = batch.push(tab_node(strip_ref, &active), ops::metrics());
    let Some(done) = batch.run().await else {
        return;
    };
    let (Some(viewport), Some(strip), Some(tab)) =
        (done.get(viewport), done.get(strip), done.get(tab))
    else {
        return;
    };
    let metrics = ScrollMetrics {
        scroll_width: viewport.scroll_width,
        client_width: viewport.client_width,
        scroll_left: viewport.scroll_left,
    };
    if metrics.scroll_width - metrics.client_width <= 0.0 {
        return;
    }
    let fade = strip.padding_left;
    let left = reveal_left(tab.offset_left, tab.offset_width, &metrics, fade);
    if (left - metrics.scroll_left).abs() < 1.0 {
        return;
    }
    let behavior = if smooth_scrolls().await {
        ScrollBehavior::Smooth
    } else {
        ScrollBehavior::Auto
    };
    viewport_ref.scroll_to(Some(left), None, behavior);
}

/// The centred tab strip of the Library band: the Settings tab's gear, an LB glyph, one tab per library tab, an RB
/// glyph and `trailing` (the Power button). The active tab carries a 60u accent underline that slides to the new tab
/// (transform transition); a tab drawn as bubbles ("Icons for tabs") has none, its bubbles' outline turns blue instead.
/// When the tabs are wider than the band they scroll horizontally, keeping the active tab in view, while the glyphs
/// stay at the ends: a scroll bar shows under them only then (tab_scroll_bar.rs), and the strip scrolls by dragging it
/// (mouse or touch), the wheel and the right stick's left / right. A focus container that remembers its last focused
/// tab.
#[component]
pub fn TabStrip(props: TabStripProps) -> Element {
    let TabStripProps {
        tabs,
        active,
        on_select,
        on_add,
        shown,
        icons,
        on_down,
        trailing,
    } = props;
    let t = use_t();
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(TABS_KEY.to_string()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        preferred_child_focus_key: Some(tab_focus_key(&active)),
        ..Default::default()
    });
    let box_ref = use_node_ref();
    let viewport_ref = use_node_ref();
    let strip_ref = use_node_ref();
    let line_ref = use_node_ref();
    let overflow = use_strip_overflow(viewport_ref, strip_ref);
    let layer = use_layer_id();
    use_strip_scrolling(viewport_ref, box_ref, overflow, &layer, shown);

    // The underline follows the active tab's box. Its position is written straight to the element: the first
    // measurement is painted without a transition (otherwise every entrance slides it in from the strip's left edge),
    // later ones slide. Re-measured when the strip or a tab resizes (rem follows the viewport height) and when the
    // display font has loaded.
    let latest_active = use_latest(active.clone());
    let measure = use_callback(move |_: ()| {
        spawn(place_underline(strip_ref, line_ref, latest_active.cloned()));
    });

    // Callbacks run in the component's scope, so their tasks belong to it; an effect has no scope to spawn in.
    let reveal =
        use_callback(move |active: String| spawn(reveal_tab(viewport_ref, strip_ref, active)));
    let measure_with_fonts = use_callback(move |_: ()| {
        spawn(async move {
            dom::fonts_ready().await;
            measure.call(());
        })
    });

    // The tab LB / RB (or a click) makes active scrolls fully into view, clear of the strip's faded ends (the strip's
    // 2.4rem side padding is the fade's width), so it and its underline are never half faded.
    use_layout_effect_with(
        (active.clone(), tabs.clone(), icons),
        move |(active, _, _)| {
            measure.call(());
            let task = reveal.call(active.clone());
            move || task.cancel()
        },
    );

    use_effect_with((tabs.clone(), icons), move |_| {
        let fonts = measure_with_fonts.call(());
        let stops = unsubscribe_all(vec![
            dom::observe_resize(strip_ref, move |_| measure.call(())),
            dom::observe_resize_all(strip_ref, "[data-tab-id]", move |_| measure.call(())),
        ]);
        move || {
            fonts.cancel();
            stops();
        }
    });

    // The Settings tab's gear stands left of the LB glyph, outside the scrolling strip; the other tabs are in it.
    let settings_tab = tabs.iter().find(|tab| tab.id == LIBRARY_SETTINGS_TAB);
    let strip_tabs = tabs.iter().filter(|tab| tab.id != LIBRARY_SETTINGS_TAB);

    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{focusable.node}",
                class: cx!("library__tabs-group", overflow.then_some("library__tabs-group--scrolls")),
                role: "tablist",
                aria_label: t.t("library.tabs.label"),
                if let Some(tab) = settings_tab {
                    Tab {
                        tab: tab.clone(),
                        active: tab.id == active,
                        icons,
                        on_select,
                        on_down,
                    }
                }
                span {
                    class: "hint__glyph hint__glyph--lb library__tabs-glyph",
                    aria_hidden: "true",
                    "LB"
                }
                div { "data-ref": "{box_ref}", class: "library__tabs-box",
                    div { "data-ref": "{viewport_ref}", class: "library__tabs",
                        div { "data-ref": "{strip_ref}", class: "library__tabs-strip",
                            for tab in strip_tabs {
                                Tab {
                                    key: "{tab.id}",
                                    tab: tab.clone(),
                                    active: tab.id == active,
                                    icons,
                                    on_select,
                                    on_down,
                                }
                            }
                            AddTab { on_add }
                            span {
                                "data-ref": "{line_ref}",
                                class: "library__tab-underline",
                                aria_hidden: "true",
                            }
                        }
                    }
                    if overflow {
                        TabScrollBar { viewport_ref, strip_ref }
                    }
                }
                span {
                    class: "hint__glyph hint__glyph--rb library__tabs-glyph",
                    aria_hidden: "true",
                    "RB"
                }
                {trailing}
            }
        }
    }
}

/// How a tab scrolls into view when it takes the focus.
const TAB_SCROLL: ScrollIntoViewOptions = ScrollIntoViewOptions {
    inline: Some(ScrollLogicalPosition::Nearest),
    block: Some(ScrollLogicalPosition::Nearest),
    pointer: None,
};

#[component]
fn Tab(
    tab: LibraryTab,
    active: bool,
    icons: bool,
    on_select: EventHandler<String>,
    on_down: Option<Callback<(), bool>>,
) -> Element {
    let tab_id = tab.id.clone();
    let on_press = use_callback(move |_: ()| on_select.call(tab_id.clone()));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(tab_focus_key(&tab.id)),
        on_press: Some(on_press),
        on_arrow_press: Some(Rc::new(move |direction, _details| match on_down {
            Some(on_down) if direction == Direction::Down => on_down.call(()),
            _ => true,
        })),
        scroll: Some(TAB_SCROLL.into()),
        ..Default::default()
    });
    let settings = tab.id == LIBRARY_SETTINGS_TAB;
    let custom_filters = use_custom_filters();
    let has_groups = tab.groups.as_ref().is_some_and(|groups| !groups.is_empty());
    // "Icons for tabs": a tab with filters draws them, each choice its icon or else its words. All Games (no filters)
    // and a tab none of whose choices has an icon (only developers, say) keep their name.
    let parts = use_memo_with(
        (settings, icons, tab.groups.clone(), custom_filters),
        |(settings, icons, groups, custom_filters)| {
            let groups = groups.as_ref().filter(|groups| !groups.is_empty())?;
            if *settings || !*icons {
                return None;
            }
            let custom_icons: HashMap<&str, &str> = custom_filters
                .iter()
                .map(|filter| (filter.id.as_str(), filter.icon.as_str()))
                .collect();
            let custom_icon = |id: &str| custom_icons.get(id).map(|icon| icon.to_string());
            let groups: Vec<Vec<DrawnPart>> = groups
                .iter()
                .map(|group| {
                    group
                        .iter()
                        .map(|part| DrawnPart {
                            part: part.clone(),
                            icon: tab_part_icon(part, Some(&custom_icon)),
                        })
                        .collect()
                })
                .collect();
            groups
                .iter()
                .flatten()
                .any(DrawnPart::is_icon)
                .then(|| Rc::new(groups))
        },
    );
    let drawn = parts.is_some();
    // With "Icons for tabs" on, a tab without filters (All Games) shows its name in a bubble like the icons'.
    let bubble = icons && !settings && !drawn && !has_groups;
    // The Settings tab shows a gear and wrench instead of its word, and a tab its filters' icons with "Icons for tabs"
    // on: the name stays for screen readers and the tooltip.
    let name = (settings || drawn).then(|| tab.label.clone());
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            role: "tab",
            aria_selected: "{active}",
            class: cx!(
                "library__tab",
                active.then_some("library__tab--active"),
                drawn.then_some("library__tab--icons")
            ),
            "data-tab-id": "{tab.id}",
            aria_label: name.clone(),
            title: name,
            ..control.props,
            if settings {
                SettingsTabIcon { class: "library__tab-icon" }
            } else if let Some(groups) = parts {
                TabIcons { groups }
            } else if bubble {
                span { class: "library__tab-bubble", "{tab.label}" }
            } else {
                "{tab.label}"
            }
        }
    }
}

/// One choice of a tab with "Icons for tabs" on: its icon, or its words when it has none.
#[derive(Clone, PartialEq)]
struct DrawnPart {
    part: TabNamePart,
    icon: Option<Element>,
}

impl DrawnPart {
    fn is_icon(&self) -> bool {
        self.icon.is_some()
    }

    /// `kind:id`, its `data-choice` and key.
    fn choice(&self) -> String {
        format!("{}:{}", self.part.kind, self.part.id)
    }
}

/// A run's choices three to a bubble: each icon in a small circle.
fn trio_run(run: &TabRun<DrawnPart>) -> Element {
    rsx! {
        span { class: "library__tab-choice library__tab-choice--trio",
            span { class: "tab-trio tab-trio--choices",
                for (i, part) in run.parts.iter().enumerate() {
                    span {
                        key: "{part.choice()}",
                        class: "tab-trio__item tab-trio__item--{i}",
                        "data-choice": part.choice(),
                        span { class: "tab-trio__choice", {part.icon.clone()} }
                    }
                }
            }
        }
    }
}

/// A run's choices one after the other.
fn plain_run(run: &TabRun<DrawnPart>) -> Element {
    rsx! {
        for (i, part) in run.parts.iter().enumerate() {
            Fragment { key: "{part.choice()}",
                // A "+" wherever either neighbour is words; between two icons the thin gap says it.
                if i > 0 && !(part.is_icon() && run.parts[i - 1].is_icon()) {
                    span { class: "library__tab-sep", "+" }
                }
                if let Some(icon) = part.icon.clone() {
                    span { class: "library__tab-choice", "data-choice": part.choice(), {icon} }
                } else {
                    span { class: "library__tab-word", "data-choice": part.choice(), "{part.part.label}" }
                }
            }
        }
    }
}

/// A tab's choices as icons (lib/filter_choice_icons.rs tab_part_icon: the Filters sub-menus' icons): a filter's
/// choices a thin gap apart, and filters the same thin gap apart (every bubble evenly spaced), with a "·" between
/// filters and a "+" between choices of one filter wherever a choice without an icon keeps its words, as the tab's name
/// joins them. At most MAX_TAB_ICONS icons, then "+N". Icons go three to a bubble (the first three in one, the next
/// three in a second), each in a small circle, as All Platforms draws its three systems (lib/library_tabs.rs tab_runs).
#[component]
fn TabIcons(groups: Rc<Vec<Vec<DrawnPart>>>) -> Element {
    let capped = capped_tab_groups(&groups, Some(&DrawnPart::is_icon), None);
    let runs = tab_runs(&capped.groups, Some(&DrawnPart::is_icon));
    let more = capped.more;
    let rows = runs.iter().enumerate().map(|(r, run)| {
        let last = r.checked_sub(1).and_then(|prev| runs[prev].parts.last());
        // A run is never empty.
        let first = &run.parts[0];
        // Between two icons the thin gap; where either side is words, a "+" within one filter and a "·" between two.
        let words = last.filter(|last| !last.is_icon() || !first.is_icon());
        let sep = words.map(|last| {
            if last.part.kind == first.part.kind {
                "+"
            } else {
                "·"
            }
        });
        let gap = last.is_some() && words.is_none();
        rsx! {
            Fragment { key: "{first.choice()}:{r}",
                if let Some(sep) = sep {
                    span { class: "library__tab-sep", "{sep}" }
                }
                span { class: cx!("library__tab-filter", gap.then_some("library__tab-filter--gap")),
                    if run.trio {
                        {trio_run(run)}
                    } else {
                        {plain_run(run)}
                    }
                }
            }
        }
    });
    rsx! {
        span { class: "library__tab-icons", aria_hidden: "true",
            {rows}
            if more > 0 {
                span { class: "library__tab-more", "+{more}" }
            }
        }
    }
}

/// The "+" at the end of the tabs: a new tab (All Games, Title A–Z, playable games first) after the last one, shown at
/// once.
#[component]
fn AddTab(on_add: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(ADD_TAB_KEY.to_string()),
        on_press: Some(on_add),
        scroll: Some(TAB_SCROLL.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "library__tab library__tab--add",
            aria_label: t.t("library.tabs.add"),
            title: t.t("library.tabs.add"),
            ..control.props,
            Plus { aria_hidden: "true" }
        }
    }
}
