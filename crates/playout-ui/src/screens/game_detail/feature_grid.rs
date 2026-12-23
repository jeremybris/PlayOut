//! The four-square grid right of Play: the port of FeatureGrid.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use super::features::{
    Features, PeerPartyFeature, RecompFeature, RecompFeatureState, SplitScreenFeature,
    UpgradeFeature, FEATURE_FOCUS, FEATURE_SLOTS as SLOTS,
};
use crate::cx;
use crate::dom::NodeRef;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ArrowBigUp, Columns2, Network, Sparkles};
use crate::input::focus::{use_focusable, FocusContext, UseFocusableConfig};

/// The features (features.rs `Features`, a prop each) and whether Play is disabled.
#[derive(Props, Clone, PartialEq)]
pub struct FeatureGridProps {
    #[props(default)]
    pub recomp: Option<RecompFeature>,
    #[props(default)]
    pub upgrade: Option<UpgradeFeature>,
    #[props(default)]
    pub split_screen: Option<SplitScreenFeature>,
    #[props(default)]
    pub peer_party: Option<PeerPartyFeature>,
    /// Play is disabled (the game is running, or its install has just finished): PeerParty waits as well.
    pub play_disabled: bool,
}

/// The four-square grid right of Play: Recompilation and Upgrade on top, Split-screen and PeerParty (LAN play) below. A
/// feature the game does not have leaves its square empty (not focusable, so navigation passes over it); a game with
/// none of them shows no grid at all. Right from Play enters it on the last square used, else the first one there.
#[component]
pub fn FeatureGrid(props: FeatureGridProps) -> Element {
    let t = use_t();
    let play_disabled = props.play_disabled;
    let features = Features {
        recomp: props.recomp,
        upgrade: props.upgrade,
        split_screen: props.split_screen,
        peer_party: props.peer_party,
    };
    let first = SLOTS.iter().copied().find(|slot| features.has(*slot));
    let grid = use_focusable(UseFocusableConfig {
        focus_key: Some(FEATURE_FOCUS.features.to_string()),
        focusable: Some(first.is_some()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        preferred_child_focus_key: first.map(|slot| FEATURE_FOCUS.of(slot).to_string()),
        ..Default::default()
    });
    if first.is_none() {
        return rsx! {};
    }
    let empty = || rsx! { span { class: "gdetail__features-empty", aria_hidden: "true" } };
    let Features {
        recomp,
        upgrade,
        split_screen,
        peer_party,
    } = features;
    rsx! {
        FocusContext { value: grid.focus_key.clone(),
            div {
                "data-ref": "{grid.node}",
                class: "gdetail__features",
                role: "group",
                aria_label: t.t("gameDetail.features.label"),
                if let Some(recomp) = recomp {
                    RecompSquare { recomp }
                } else {
                    {empty()}
                }
                if let Some(upgrade) = upgrade {
                    UpgradeSquare { upgrade, grid_ref: grid.node }
                } else {
                    {empty()}
                }
                if let Some(split_screen) = split_screen {
                    SplitScreenSquare { split_screen, disabled: play_disabled }
                } else {
                    {empty()}
                }
                if let Some(peer_party) = peer_party {
                    PeerPartySquare { peer_party, disabled: play_disabled }
                } else {
                    {empty()}
                }
            }
        }
    }
}

/// Recompilation (UP arrow): accent-filled once a recompilation is installed, pulsing while one installs or updates.
#[component]
fn RecompSquare(recomp: RecompFeature) -> Element {
    let busy = recomp.state == RecompFeatureState::Busy;
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(FEATURE_FOCUS.recomp.to_string()),
        on_press: Some(recomp.on_press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "gdetail__feature",
                "gdetail__recomp",
                (recomp.state == RecompFeatureState::Installed).then_some("gdetail__feature--accent"),
                busy.then_some("gdetail__feature--busy")
            ),
            aria_label: "{recomp.label}",
            title: "{recomp.label}",
            aria_busy: busy.then_some("true"),
            ..control.props,
            ArrowBigUp { aria_hidden: "true" }
        }
    }
}

/// Upgrade (sparkles): opens the Upgrade menu above the grid, left-aligned with it.
///
/// PORT-NOTE: the original fell back to its own element when the grid's ref was empty; a NodeRef is never empty, and
/// the square is always inside the grid.
#[component]
fn UpgradeSquare(upgrade: UpgradeFeature, grid_ref: NodeRef) -> Element {
    let t = use_t();
    let on_press = upgrade.on_press;
    let press = use_callback(move |_: ()| on_press.call(grid_ref));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(FEATURE_FOCUS.upgrade.to_string()),
        on_press: Some(press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let label = t.t("gameDetail.features.upgrade");
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "gdetail__feature",
                "gdetail__upgrade",
                upgrade.open.then_some("gdetail__feature--open")
            ),
            aria_label: "{label}",
            title: "{label}",
            aria_haspopup: "menu",
            aria_expanded: "{upgrade.open}",
            ..control.props,
            Sparkles { aria_hidden: "true" }
        }
    }
}

/// PeerParty (network tree): starts the game through PeerParty for LAN play. Pulses while PeerParty downloads, is
/// checked or starts the game; accent-filled while this game runs through it.
#[component]
fn PeerPartySquare(peer_party: PeerPartyFeature, disabled: bool) -> Element {
    let t = use_t();
    let PeerPartyFeature {
        on_press,
        busy,
        label,
        running,
    } = peer_party;
    let press = use_callback(move |_: ()| {
        if !busy {
            on_press.call(());
        }
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(FEATURE_FOCUS.peer_party.to_string()),
        on_press: Some(press),
        disabled: Some(disabled),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let title = label.unwrap_or_else(|| t.t("gameDetail.features.peerPartyTitle"));
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "gdetail__feature",
                "gdetail__peerparty",
                running.then_some("gdetail__feature--accent"),
                busy.then_some("gdetail__feature--busy")
            ),
            disabled,
            aria_label: t.t("gameDetail.features.peerPartyPlay"),
            aria_busy: busy.then_some("true"),
            title: "{title}",
            ..control.props,
            Network { aria_hidden: "true" }
        }
    }
}

/// Split-screen (two columns): starts several copies of the game on this PC through PeerParty, one player per
/// controller. Pulses while PeerParty downloads, is checked or starts the copies; accent-filled while this game runs in
/// split-screen.
#[component]
fn SplitScreenSquare(split_screen: SplitScreenFeature, disabled: bool) -> Element {
    let t = use_t();
    let SplitScreenFeature {
        on_press,
        busy,
        label,
        running,
        players,
    } = split_screen;
    let press = use_callback(move |_: ()| {
        if !busy {
            on_press.call(());
        }
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(FEATURE_FOCUS.split_screen.to_string()),
        on_press: Some(press),
        disabled: Some(disabled),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let title = label.unwrap_or_else(|| {
        t.tv(
            "gameDetail.features.splitTitle",
            translate_vars! { "count" => players },
        )
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "gdetail__feature",
                "gdetail__splitscreen",
                running.then_some("gdetail__feature--accent"),
                busy.then_some("gdetail__feature--busy")
            ),
            disabled,
            aria_label: t.t("gameDetail.features.splitPlay"),
            aria_busy: busy.then_some("true"),
            title: "{title}",
            ..control.props,
            Columns2 { aria_hidden: "true" }
        }
    }
}
