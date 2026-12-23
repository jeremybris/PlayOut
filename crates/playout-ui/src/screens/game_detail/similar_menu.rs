//! The Similar menu (the button left of the platform pill, top right of a game's page): the ten games of the library
//! most like this one (lib/similar_games.rs), most similar first, each with how similar it is. Worked out once, when
//! the button is pressed (the menu mounts then); pressing a game opens its page over this one (Back returns here). The
//! port of SimilarMenu.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::core::Task;
use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::Game;

use crate::assets::media_url;
use crate::components::menu_item::{Menu, MenuItem};
use crate::dom::{self, use_node_ref, DomRect, ListenOptions, NodeRef, WindowInfo};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::i18n::use_t;
use crate::input::actions::{ActionHandler, ActionHandlers, ActionSource, ButtonAction};
use crate::input::focus::FocusContext;
use crate::lib::library::display_title;
use crate::lib::media::cover_url;
use crate::lib::similar_games::{similar_games, similar_pool, SimilarGame};
use crate::portal::Portal;
use crate::react::{set_if_changed, use_effect_with, use_latest, use_mount};
use crate::rt;
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::SETTINGS_STORE;
use crate::state::streaming::STREAMING_STORE;
use crate::state::ui::{Modal, UI_STORE};

const MENU_FOCUS_KEY: &str = "similarmenu";
/// Gap between the button and the menu below it (design units).
const MENU_GAP_U: f64 = 12.0;

#[derive(Props, Clone, PartialEq)]
pub struct SimilarMenuProps {
    pub game: Game,
    pub anchor: NodeRef,
    pub on_close: EventHandler<()>,
}

/// The Similar menu, anchored under the button and right-aligned with it.
#[component]
pub fn SimilarMenu(props: SimilarMenuProps) -> Element {
    let SimilarMenuProps {
        game,
        anchor,
        on_close,
    } = props;
    let t = use_t();
    // Once, when the menu opens: every game of the library is compared with this one.
    let similar: Rc<Vec<SimilarGame>> = use_hook(|| {
        let library = LIBRARY_STORE.get_state();
        let settings = SETTINGS_STORE.get_state();
        let streaming = STREAMING_STORE.get_state();
        let pool = similar_pool(
            &library.games,
            settings.settings.as_deref(),
            streaming.remote.as_deref(),
        );
        Rc::new(similar_games(&game, &pool, None))
    });
    let style = use_anchored_style(anchor, place);

    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: MENU_FOCUS_KEY.to_string(),
        preferred_child_focus_key: similar
            .first()
            .map(|first| format!("{MENU_FOCUS_KEY}:{}", first.game.id)),
        ..Default::default()
    });
    let backdrop = use_menu_close(&layer.layer_id, on_close);
    // <LayerContext.Provider value={layerId}>
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));

    let title = t.t("gameDetail.similar.title");
    let rows = similar.iter().map(
        |SimilarGame {
             game: other,
             percent,
         }| {
            let id = other.id.clone();
            let icon = match cover_url(other) {
                Some(cover) => rsx! {
                    img {
                        class: "similarmenu__cover",
                        src: media_url(&cover),
                        alt: "",
                        draggable: "false",
                    }
                },
                None => rsx! { span { class: "similarmenu__cover" } },
            };
            let spoken = t.tv(
                "gameDetail.similar.percent",
                translate_vars! { "percent" => percent },
            );
            rsx! {
                MenuItem {
                    key: "{other.id}",
                    focus_key: "{MENU_FOCUS_KEY}:{other.id}",
                    icon,
                    label: display_title(other),
                    trailing: rsx! {
                        span { class: "similarmenu__percent", aria_label: "{spoken}", "{percent}%" }
                    },
                    on_press: move |_| {
                        on_close.call(());
                        UI_STORE.open_modal(Modal::Detail { game_id: id.clone() });
                    },
                }
            }
        },
    );

    rsx! {
        Portal {
            div { "data-ref": "{backdrop}", class: "playmenu-backdrop",
                FocusContext { value: MENU_FOCUS_KEY,
                    div {
                        "data-ref": "{layer.node}",
                        class: "playmenu similarmenu",
                        style: "{style}",
                        role: "menu",
                        aria_label: "{title}",
                        "data-focus-key": MENU_FOCUS_KEY,
                        p { class: "similarmenu__title", "{title}" }
                        if similar.is_empty() {
                            p { class: "playmenu__status", {t.t("gameDetail.similar.none")} }
                        } else {
                            Menu { aria_label: title.clone(), class: "similarmenu__list", {rows} }
                        }
                    }
                }
            }
        }
    }
}

/// `Math.round`: halves go up.
pub(super) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Menu position: right-aligned with the anchor, its top MENU_GAP_U below it.
fn place(rect: DomRect, window: &WindowInfo) -> String {
    let unit = window.inner_height / 1080.0;
    format!(
        "right: {}px; top: {}px;",
        js_round(window.inner_width - rect.right),
        js_round(rect.bottom + MENU_GAP_U * unit)
    )
}

/// The inline style that puts a menu at its button, from `place`; worked out again whenever the window is resized.
/// (What `useState(() => place(anchor))` and its resize effect were, here and in UpgradeMenu.tsx.)
///
/// PORT-NOTE: the original measured the anchor while rendering. The page answers a moment later here, so the menu is
/// laid out but not shown until its place is known.
pub(super) fn use_anchored_style(
    anchor: NodeRef,
    place: fn(DomRect, &WindowInfo) -> String,
) -> String {
    let mut style = use_signal(|| "visibility: hidden;".to_string());
    use_effect_with(anchor, move |&anchor| {
        // Only the newest measurement counts, and none once the menu is gone.
        let pending: Rc<Cell<Option<Task>>> = Rc::new(Cell::new(None));
        let update = {
            let pending = pending.clone();
            move || {
                let task = rt::spawn_detached(async move {
                    let (rect, window) = futures::join!(anchor.rect(), dom::window_info());
                    if let (Some(rect), Some(window)) = (rect, window) {
                        set_if_changed(&mut style, place(rect, &window));
                    }
                });
                if let Some(previous) = pending.replace(Some(task)) {
                    previous.cancel();
                }
            }
        };
        update();
        let off = dom::listen(
            NodeRef::window(),
            "resize",
            ListenOptions::FRAME,
            move |_event| update(),
        );
        move || {
            off();
            if let Some(task) = pending.take() {
                task.cancel();
            }
        }
    });
    style()
}

/// B on the menu's layer and a click on its backdrop close it. Returns the ref for the backdrop's element.
/// (`onBackdropClick` compared `event.target` with `event.currentTarget`: here a listener that only hears clicks on
/// the backdrop itself.)
pub(super) fn use_menu_close(layer_id: &str, on_close: EventHandler<()>) -> NodeRef {
    // The handler of the newest render: a Dioxus handler of an older one may be gone.
    let latest_close = use_latest(on_close);
    let close = move || {
        let on_close = latest_close.cloned();
        on_close.call(());
    };
    let back: ActionHandler = Rc::new(move |_action: ButtonAction, _source: ActionSource| {
        close();
        true
    });
    use_action_handlers_on_layer(
        layer_id,
        [(ButtonAction::Back, back)]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    let backdrop = use_node_ref();
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            close()
        })
    });
    backdrop
}

// PORT-NOTE: SimilarMenu.tsx has no test file; this checks the one pure step of it.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sits_right_aligned_below_its_button() {
        let rect = DomRect {
            right: 1500.4,
            bottom: 80.0,
            ..Default::default()
        };
        let window = WindowInfo {
            inner_width: 1920.0,
            inner_height: 1080.0,
            ..Default::default()
        };
        assert_eq!(place(rect, &window), "right: 420px; top: 92px;");
    }
}
