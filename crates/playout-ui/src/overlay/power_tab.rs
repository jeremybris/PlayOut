//! The overlay's Power tab: the port of overlay/PowerTab.tsx.

use dioxus::prelude::*;

use super::game_actions::GameActions;
use super::parts::OverlayGroup;
use crate::i18n::use_t;
use crate::screens::quick_panel::power_menu::PowerMenu;

/// Power tab: the game actions again, then PlayOut's power menu (sleep, restart, shut down…).
#[component]
pub fn PowerTab() -> Element {
    let t = use_t();
    rsx! {
        OverlayGroup { title: t.t("overlay.power.game"),
            GameActions { focus_key: "overlay:power:game" }
        }
        OverlayGroup { title: t.t("overlay.power.power"),
            PowerMenu { focus_key: "overlay:power" }
        }
    }
}
