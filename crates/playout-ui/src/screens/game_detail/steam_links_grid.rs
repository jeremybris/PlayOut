//! The four Steam link squares of a game's page: the port of SteamLinksGrid.tsx.

use dioxus::prelude::*;
use playout_shared::types::Game;
use playout_shared::web_viewer::{steam_workshop_unknown, SteamLinkKind, STEAM_LINK_KINDS};

use super::steam_links::{steam_links_of, STEAM_LINK_FOCUS};
use super::web_viewer::WebViewer;
use crate::api::client::api;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::simple::SI_STEAM;
use crate::icons::{BookOpen, ScrollText, Wrench};
use crate::input::focus::{use_focusable, FocusContext, UseFocusableConfig};
use crate::react::use_effect_with;
use crate::rt;

/// Steam's own mark (simple-icons), drawn in the text colour like the lucide glyphs beside it.
#[component]
fn SteamMark() -> Element {
    rsx! {
        svg { view_box: "0 0 24 24", fill: "currentColor", "aria-hidden": "true",
            path { d: SI_STEAM.path }
        }
    }
}

/// `ICONS[kind]`.
fn icon_of(kind: SteamLinkKind) -> Element {
    match kind {
        SteamLinkKind::Store => rsx! { SteamMark {} },
        SteamLinkKind::Workshop => rsx! { Wrench { aria_hidden: "true" } },
        SteamLinkKind::Pcgamingwiki => rsx! { BookOpen { aria_hidden: "true" } },
        SteamLinkKind::Guides => rsx! { ScrollText { aria_hidden: "true" } },
    }
}

/// The four squares in grid order (the shared STEAM_LINK_KINDS order).
const SLOTS: [SteamLinkKind; 4] = STEAM_LINK_KINDS;

/// The Steam links of a Steam game, a second four-square grid right of the feature grid (right of Play when the game
/// has no features), the same squares: Steam store page, Workshop, PCGamingWiki and Steam Guides, top left to bottom
/// right. Workshop leaves its square empty unless Steam says the game has one; when that is not known yet the page
/// asks main (`steam_workshop_check`, once per game per run there) and the square appears with the game's next
/// update if Steam says yes. A square opens its page in the in-app web viewer (web_viewer.rs), so the user stays in
/// PlayOut. Right from the feature grid (or Play) enters it on the last square used, else the first one. Nothing
/// shows for any other game.
#[component]
pub fn SteamLinksGrid(game: Game) -> Element {
    let t = use_t();
    let links = steam_links_of(&game);
    let unknown = steam_workshop_unknown(&game);
    use_effect_with((game.id.clone(), unknown), |(id, unknown)| {
        if !*unknown {
            return;
        }
        let id = id.clone();
        // The answer comes back as the game's own update; no answer leaves the square empty.
        rt::spawn_detached(async move {
            let _ = api().steam_workshop_check(&id).await;
        });
    });
    let mut viewing = use_signal(|| None::<SteamLinkKind>);
    let first = links
        .as_ref()
        .and_then(|links| links.kinds.first().copied());
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(STEAM_LINK_FOCUS.links.to_string()),
        focusable: Some(links.is_some()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        preferred_child_focus_key: first.map(|kind| STEAM_LINK_FOCUS.of(kind).to_string()),
        ..Default::default()
    });
    let Some(links) = links else {
        return rsx! {};
    };
    let viewed = viewing();
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{focusable.node}",
                class: "gdetail__features gdetail__steam-links",
                role: "group",
                aria_label: t.t("webViewer.links.label"),
                for kind in SLOTS {
                    LinkSlot {
                        key: "{kind}",
                        kind,
                        shown: links.kinds.contains(&kind),
                        open: viewed == Some(kind),
                        on_press: move |_| viewing.set(Some(kind)),
                    }
                }
            }
            if let Some(kind) = viewed {
                WebViewer {
                    kind,
                    app_id: links.app_id,
                    title: t.t(&format!("webViewer.links.{kind}")),
                    on_close: move |_| viewing.set(None),
                }
            }
        }
    }
}

/// One place of the grid: the link's square, or an empty one (the two branches of the `.map` in the original; one
/// component, as every entry of a keyed list is the same kind of node here). It adds no element of its own.
#[component]
fn LinkSlot(kind: SteamLinkKind, shown: bool, open: bool, on_press: EventHandler<()>) -> Element {
    rsx! {
        if shown {
            LinkSquare { kind, open, on_press }
        } else {
            span { class: "gdetail__features-empty", aria_hidden: "true" }
        }
    }
}

#[component]
fn LinkSquare(kind: SteamLinkKind, open: bool, on_press: EventHandler<()>) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(STEAM_LINK_FOCUS.of(kind).to_string()),
        on_press: Some(on_press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "gdetail__feature",
                format!("gdetail__steam-link--{kind}"),
                open.then_some("gdetail__feature--open")
            ),
            aria_label: t.t(&format!("webViewer.links.{kind}")),
            title: t.t(&format!("webViewer.links.{kind}Title")),
            "aria-haspopup": "dialog",
            ..control.props,
            {icon_of(kind)}
        }
    }
}
