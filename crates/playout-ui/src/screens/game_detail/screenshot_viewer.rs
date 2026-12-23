//! The full-size screenshot viewer: the port of ScreenshotViewer.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::SteamScreenshot;

use crate::assets::media_url;
use crate::components::icon_button::{IconButton, IconButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::cx;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ChevronLeft, ChevronRight, X};
use crate::input::actions::{ActionHandler, ActionHandlers, ActionSource, ButtonAction};
use crate::input::focus::Direction;
use crate::lib::screenshots::step_screenshot;
use crate::react::use_latest;

const VIEWER_FOCUS: &str = "detail:shots-viewer";
const IMAGE_FOCUS: &str = "detail:shots-viewer:image";

#[derive(Props, Clone, PartialEq)]
pub struct ScreenshotViewerProps {
    pub shots: Vec<SteamScreenshot>,
    /// The screenshot shown first.
    pub start: usize,
    pub on_close: EventHandler<()>,
}

/// A Steam game's store screenshots full size, one at a time, over the game page. Left / right (D-pad, arrow keys,
/// the on-screen arrows) and LB / RB step through them, wrapping round; A on the picture shows the next one; B,
/// Escape, the X or a click beside the picture closes it and focus goes back to the thumbnail it opened from.
#[component]
pub fn ScreenshotViewer(props: ScreenshotViewerProps) -> Element {
    let ScreenshotViewerProps {
        shots,
        start,
        on_close,
    } = props;
    let t = use_t();
    let total = shots.len();
    let mut index = use_signal(|| step_screenshot(start, 0, total));
    let latest_total = use_latest(total);
    let step = use_callback(move |delta: i64| {
        let current = *index.peek();
        index.set(step_screenshot(current, delta, latest_total()));
    });
    let shown = index();
    let shot = shots.get(shown).cloned();
    let many = total > 1;
    let number = shown + 1;

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            bare: true,
            scrim: true,
            focus_key: VIEWER_FOCUS,
            preferred_child_focus_key: IMAGE_FOCUS,
            on_close,
            aria_label: t.tv(
                "gameDetail.screenshots.viewer",
                translate_vars! { "number" => number, "total" => total },
            ),
            class: "shot-viewer",
            ViewerActions { on_step: step }
            div { class: "shot-viewer__stage",
                if many {
                    IconButton {
                        icon: rsx! { ChevronLeft {} },
                        aria_label: t.t("gameDetail.screenshots.previous"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:prev",
                        class: "shot-viewer__arrow",
                        on_press: move |_| step.call(-1),
                    }
                }
                if let Some(shot) = shot {
                    ViewerImage { shot, many, on_step: step }
                }
                if many {
                    IconButton {
                        icon: rsx! { ChevronRight {} },
                        aria_label: t.t("gameDetail.screenshots.next"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:next",
                        class: "shot-viewer__arrow",
                        on_press: move |_| step.call(1),
                    }
                }
            }
            div { class: "shot-viewer__footer",
                span { class: "shot-viewer__count", aria_live: "polite", "{number} / {total}" }
                IconButton {
                    icon: rsx! { X {} },
                    aria_label: t.t("gameDetail.screenshots.close"),
                    variant: IconButtonVariant::Glass,
                    focus_key: "{VIEWER_FOCUS}:close",
                    on_press: on_close,
                }
            }
        }
    }
}

/// LB / RB step from anywhere in the viewer (registered inside the Modal, so on its action layer).
#[component]
fn ViewerActions(on_step: EventHandler<i64>) -> Element {
    let by = |delta: i64| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            on_step.call(delta);
            true
        })
    };
    use_action_handlers(
        [(ButtonAction::Lb, by(-1)), (ButtonAction::Rb, by(1))]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    rsx! {}
}

/// The picture: focused first; left / right step instead of moving focus, A shows the next one.
#[component]
fn ViewerImage(shot: SteamScreenshot, many: bool, on_step: EventHandler<i64>) -> Element {
    let t = use_t();
    let on_press = use_callback(move |_: ()| on_step.call(1));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(IMAGE_FOCUS.to_string()),
        on_press: Some(on_press),
        on_arrow_press: Some(Rc::new(move |direction, _details| {
            if !many || !matches!(direction, Direction::Left | Direction::Right) {
                return true;
            }
            on_step.call(if direction == Direction::Left { -1 } else { 1 });
            false
        })),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let thumb = media_url(shot.local.as_deref().unwrap_or(&shot.thumbnail));
    // A list of one: only in a list does another `key` make a new element, which never shows the picture before.
    let full = [shot.full];
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("shot-viewer__frame", control.focused.then_some("shot-viewer__frame--focused")),
            role: "img",
            aria_label: t.t("gameDetail.screenshots.image"),
            ..control.props,
            // The thumbnail shows at once (it is already loaded); the full size draws over it when it arrives.
            img { class: "shot-viewer__thumb", src: "{thumb}", alt: "", draggable: "false" }
            for url in full {
                img {
                    key: "{url}",
                    class: "shot-viewer__image",
                    src: media_url(&url),
                    alt: "",
                    draggable: "false",
                }
            }
        }
    }
}
