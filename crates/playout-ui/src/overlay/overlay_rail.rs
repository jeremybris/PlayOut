//! The overlay's icon rail: the port of overlay/OverlayRail.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use super::overlay_store::{use_overlay_store, OverlayTab, OVERLAY_STORE};
use super::shared::{rail_key, tab_label, PANEL_FOCUS_KEY, RAIL_FOCUS_KEY};
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{Download, Gauge, Monitor, Music, Network, Power, Settings, Users};
use crate::input::focus::{
    set_focus, use_focusable, FocusContext, FocusDetails, UseFocusableConfig,
};
use crate::spatial::FocusHandler;

/// `TAB_ICONS[tab]`.
fn tab_icon(tab: OverlayTab) -> Element {
    match tab {
        OverlayTab::Performance => rsx! { Gauge {} },
        OverlayTab::Music => rsx! { Music {} },
        OverlayTab::Display => rsx! { Monitor {} },
        OverlayTab::Downloads => rsx! { Download {} },
        OverlayTab::Friends => rsx! { Users {} },
        OverlayTab::Peerparty => rsx! { Network {} },
        OverlayTab::Settings => rsx! { Settings {} },
        OverlayTab::Power => rsx! { Power {} },
    }
}

/// The left icon rail: Performance, Music, Display, Downloads and Friends at the top, Settings and Power at the bottom.
/// Friends comes last of the top group, so the tabs that were there keep their places (and their LB / RB steps). While
/// the game under the overlay runs through PeerParty, PeerParty stands in Friends' place (rail_tabs).
/// Focusing an entry shows its tab (the gamepad browses the tabs by moving up and down); A or a click moves into the
/// panel.
#[component]
pub fn OverlayRail() -> Element {
    let tab = use_overlay_store(|s| s.tab);
    let peer_party = use_overlay_store(|s| s.peer_party);
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(RAIL_FOCUS_KEY.to_string()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        // Coming back from the panel lands on the tab being shown, never on a neighbour that would switch tabs.
        preferred_child_focus_key: Some(rail_key(tab)),
        ..Default::default()
    });
    let t = use_t();
    let node = focusable.node;
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            nav {
                "data-ref": "{node}",
                class: "ov-rail",
                aria_label: t.t("overlay.rail.label"),
                div { class: "ov-rail__group",
                    RailItem { tab: OverlayTab::Performance }
                    RailItem { tab: OverlayTab::Music }
                    RailItem { tab: OverlayTab::Display }
                    RailItem { tab: OverlayTab::Downloads }
                    // Keyed: the one that takes the other's place is a new entry. Dioxus would otherwise keep the entry and
                    // change its tab, and its focus key is registered once, when it mounts.
                    for tab in [if peer_party { OverlayTab::Peerparty } else { OverlayTab::Friends }] {
                        RailItem { key: "{tab}", tab }
                    }
                }
                div { class: "ov-rail__group",
                    RailItem { tab: OverlayTab::Settings }
                    RailItem { tab: OverlayTab::Power }
                }
            }
        }
    }
}

#[component]
fn RailItem(tab: OverlayTab) -> Element {
    let selected = use_overlay_store(move |s| s.tab == tab);
    let label = tab_label(&use_t(), tab);
    // A mouse passing over the rail only highlights; it takes a click to switch.
    let on_focus: FocusHandler = Rc::new(move |_layout, details: FocusDetails| {
        if details.source.as_deref() != Some("mouse") {
            OVERLAY_STORE.set_tab(tab);
        }
    });
    let on_press = use_callback(move |_: ()| {
        OVERLAY_STORE.set_tab(tab);
        set_focus(PANEL_FOCUS_KEY);
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(rail_key(tab)),
        on_focus: Some(on_focus),
        on_press: Some(on_press),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!("ov-rail__item", selected.then_some("ov-rail__item--on")),
            aria_label: "{label}",
            aria_current: selected.then_some("page"),
            title: "{label}",
            ..control.props,
            {tab_icon(tab)}
        }
    }
}
