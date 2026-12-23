//! The bar of controller glyphs at the bottom right: the port of ButtonHints.tsx.

use dioxus::prelude::*;

use crate::cx;
use crate::hooks::use_action_handlers::use_layer_id;
use crate::icons::{ArrowUpDown, Copy, Menu};
use crate::input::actions::layer_order;
use crate::lib::hint_button::display_button;
pub use crate::lib::hint_button::HintButton;
use crate::portal::Portal;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_id};
use crate::state::settings::use_settings_store;
use crate::state::ui::{use_ui_store, InputMethod};
use crate::store::{create, StoreApi};

/// The bars with something to say, each with the order of the layer it is on.
static BARS: StoreApi<Vec<(String, u64)>> = create(Vec::new);

/// Whether another bar is on a layer above the one of `id`.
fn is_covered(bars: &[(String, u64)], id: &str) -> bool {
    let own = bars.iter().find(|(bar, _)| bar == id);
    own.is_some_and(|(_, own)| bars.iter().any(|(_, order)| order > own))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hint {
    /// The standard-layout button for the action (`A` = accept, `B` = back); drawn swapped when `settings.input.swapAB`
    /// is on.
    pub button: HintButton,
    pub label: String,
}

#[derive(Props, Clone, PartialEq)]
pub struct ButtonHintsProps {
    pub hints: Vec<Hint>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// The letters of a glyph; empty for the ones drawn as an icon.
const fn glyph_text(button: HintButton) -> &'static str {
    match button {
        HintButton::A => "A",
        HintButton::B => "B",
        HintButton::X => "X",
        HintButton::Y => "Y",
        HintButton::Lb => "LB",
        HintButton::Rb => "RB",
        HintButton::Lt => "LT",
        HintButton::Rt => "RT",
        HintButton::Start => "",
        HintButton::Select => "",
        HintButton::Dpad => "",
        HintButton::Rs => "RS",
    }
}

/// Bottom-right bar of controller glyphs with labels ("A Select  B Back"). Hidden while the mouse or touch is the
/// active input method. Portaled out of the tree so it sits at the screen edge even when rendered inside a modal (whose
/// transform would otherwise contain the fixed bar). Render one per screen/modal. With the 'Swap A and B' setting on
/// (Nintendo layout) the A and B glyphs are swapped to match input/gamepad.rs.
///
/// PORT-NOTE: only the bar of the topmost window shows. The original drew the bars of all open windows in the same
/// corner, so a window opened from Settings (a game's Recompilation page) had two texts written over each other.
#[component]
pub fn ButtonHints(props: ButtonHintsProps) -> Element {
    let input_method = use_ui_store(|s| s.input_method);
    let swap_ab = use_settings_store(|s| {
        s.settings
            .as_deref()
            .is_some_and(|settings| settings.input.swap_ab)
    });
    let id = use_id();
    let layer_id = use_layer_id();
    use_effect_with(
        (props.hints.is_empty(), id.clone(), layer_id),
        |(empty, id, layer_id)| {
            if *empty {
                return no_cleanup();
            }
            let id = id.clone();
            let order = layer_order(layer_id);
            BARS.set_state(|bars| bars.push((id.clone(), order)));
            cleanup(move || BARS.set_state(|bars| bars.retain(|(bar, _)| *bar != id)))
        },
    );
    let covered = BARS.use_select(move |bars| is_covered(bars, &id));
    if matches!(input_method, InputMethod::Mouse | InputMethod::Touch)
        || props.hints.is_empty()
        || covered
    {
        return rsx! {};
    }
    rsx! {
        Portal {
            div { class: cx!("hints", props.class), aria_hidden: "true",
                for hint in props.hints {
                    HintView { key: "{hint.button.as_str()}:{hint.label}", hint, swap_ab }
                }
            }
        }
    }
}

/// One glyph and its label (the body of the `.map` in the original: it has no hooks and no DOM of its own beyond it).
#[component]
fn HintView(hint: Hint, swap_ab: bool) -> Element {
    let shown = display_button(hint.button, swap_ab);
    rsx! {
        span { class: "hint",
            span { class: cx!("hint__glyph", format!("hint__glyph--{}", shown.as_str())),
                // PORT-NOTE: `size="60%"` was the svg's width and height attributes; IconProps.size is a number, so the
                // percentage goes in as the width and height style properties, which size the box the same.
                match shown {
                    HintButton::Start => rsx! { Menu { width: "60%", height: "60%" } },
                    HintButton::Select => rsx! { Copy { width: "60%", height: "60%" } },
                    HintButton::Dpad => rsx! { ArrowUpDown { width: "60%", height: "60%" } },
                    other => rsx! { {glyph_text(other)} },
                }
            }
            span { class: "hint__label", "{hint.label}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_covered;

    #[test]
    fn only_the_bar_of_the_topmost_window_shows() {
        let bars = [("settings".to_string(), 1), ("recomp".to_string(), 3)];
        assert!(is_covered(&bars, "settings"));
        assert!(!is_covered(&bars, "recomp"));
        assert!(!is_covered(&bars[..1], "settings"));
        // Not registered yet (its first render): shown.
        assert!(!is_covered(&bars, "new"));
    }
}
