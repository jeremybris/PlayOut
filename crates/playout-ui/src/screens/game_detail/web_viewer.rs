//! The in-app web viewer of a Steam game's links: the port of WebViewer.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use playout_shared::web_viewer::{
    SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerHeld, WebViewerState,
};

use super::similar_menu::js_round;
use super::steam_links::{WEB_VIEWER_LINE_STEP, WEB_VIEWER_PAGE_SHARE};
use crate::api::client::{api, is_mock};
use crate::api_ctx;
use crate::components::button::{Button, ButtonVariant};
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::icon_button::{IconButton, IconButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::dom::{self, use_node_ref, ListenOptions, NodeRef};
use crate::hooks::use_action_handlers::{use_action_handlers, use_layer_id};
use crate::i18n::use_t;
use crate::icons::{ArrowLeft, ArrowRight, ExternalLink, RotateCw, X};
use crate::input::actions::{
    add_layer_listener, top_layer, ActionHandler, ActionHandlers, ActionSource, ButtonAction,
};
use crate::input::gamepad::set_gamepad_active_elsewhere;
use crate::lib::log::{create_log, Log};
use crate::portal::Portal;
use crate::react::{use_effect_with, use_latest, use_mount, use_unmount};
use crate::rt;

const LOG: Log = create_log("web-viewer");

const VIEWER_FOCUS: &str = "detail:web-viewer";
const CLOSE_FOCUS: &str = "detail:web-viewer:close";

#[derive(Props, Clone, PartialEq)]
pub struct WebViewerProps {
    pub kind: SteamLinkKind,
    pub app_id: i64,
    /// The link's name ("Steam Workshop"), until the page has its own title.
    pub title: String,
    pub on_close: EventHandler<()>,
}

/// `void api.webViewerAction(action).catch(() => undefined)`.
fn act(action: WebViewerAction) {
    rt::spawn_detached(async move {
        let _ = api().web_viewer_action(action).await;
    });
}

/// `void api.scrollWebViewer(Math.round(deltaY)).catch(() => undefined)`.
async fn scroll(delta_y: f64) {
    let _ = api().scroll_web_viewer(js_round(delta_y)).await;
}

/// A Steam game's link (Store, Workshop, PCGamingWiki, Guides) inside PlayOut: a large panel over the game page with
/// PlayOut's own top bar (the page's title and site, Back, Forward, Reload, Open in browser, Close) and, below it, the
/// page itself, which main lays over the panel's empty body (the core's web_viewer: a sandboxed view on its own
/// session, limited to Steam's and PCGamingWiki's sites; other links open in the default browser). Mouse, touch and
/// keyboard work in the page as in a browser. Controller: B goes back (closes on the first page), LB / RB back /
/// forward, the D-pad's up / down and the right stick scroll the page, X reloads, Y opens the page in the default
/// browser, A presses the bar's focused button. It closes with the game page and when a game starts. The preview (mock
/// API) shows a placeholder where the page would be.
#[component]
pub fn WebViewer(props: WebViewerProps) -> Element {
    let WebViewerProps {
        kind,
        app_id,
        title,
        on_close,
    } = props;
    let t = use_t();
    let mut state = use_signal(|| None::<WebViewerState>);
    let page = use_node_ref();
    let latest_close = use_latest(on_close);
    let close = move || {
        let on_close = latest_close.cloned();
        on_close.call(());
    };

    // Open the page, follow its state; main closing it (a game started, Escape in the page) closes the panel.
    use_effect_with((kind, app_id), move |&(kind, app_id)| {
        let live = Rc::new(Cell::new(true));
        let opened = Rc::new(Cell::new(false));
        let off = api_ctx::on(PlayOutEventName::WebViewerState, {
            let live = live.clone();
            let opened = opened.clone();
            move |event| {
                let PlayOutEvent::WebViewerState(next) = event else {
                    return;
                };
                if !live.get() || !opened.get() {
                    return;
                }
                if next.open {
                    // A copy of the handle: this listener is an `Fn`.
                    let mut state = state;
                    state.set(Some(next.clone()));
                } else {
                    close();
                }
            }
        });
        // Detached, with the original's `live` flag: a request on its way is never dropped halfway.
        rt::spawn_detached({
            let live = live.clone();
            async move {
                match api().open_web_viewer(kind, app_id).await {
                    Ok(next) => {
                        if !live.get() {
                            return;
                        }
                        opened.set(true);
                        state.set(Some(next));
                    }
                    Err(err) => {
                        LOG.warn(format_args!("openWebViewer failed: {err}"));
                        if live.get() {
                            close();
                        }
                    }
                }
            }
        });
        move || {
            live.set(false);
            off();
        }
    });

    // The page goes away with the panel (B, Close, the game page closing).
    use_unmount(|| {
        rt::spawn_detached(async {
            if let Err(err) = api().close_web_viewer().await {
                LOG.warn(format_args!("closeWebViewer failed: {err}"));
            }
        });
    });

    // The controller keeps working once the page has the keyboard focus (a view inside PlayOut's window), as long as
    // PlayOut is the foreground window.
    use_mount(|| {
        let window_focused = Rc::new(Cell::new(true));
        // PORT-NOTE: `document.hasFocus()` is answered a moment later here; an event that comes first is newer.
        let told = Rc::new(Cell::new(false));
        let asking = rt::spawn_detached({
            let window_focused = window_focused.clone();
            let told = told.clone();
            async move {
                if let Some(window) = dom::window_info().await {
                    if !told.get() {
                        window_focused.set(window.has_focus);
                    }
                }
            }
        });
        let off = api_ctx::on(PlayOutEventName::WindowFocus, {
            let window_focused = window_focused.clone();
            move |event| {
                if let PlayOutEvent::WindowFocus(payload) = event {
                    told.set(true);
                    window_focused.set(payload.focused);
                }
            }
        });
        set_gamepad_active_elsewhere(Some(Rc::new(move || window_focused.get())));
        move || {
            asking.cancel();
            off();
            set_gamepad_active_elsewhere(None);
        }
    });

    // Where the page sits: the panel's empty body, measured again while the panel animates in and on every resize.
    use_mount(move || {
        let live = Rc::new(Cell::new(true));
        let last = Rc::new(Cell::new(None::<WebViewerBounds>));
        let measure = {
            let live = live.clone();
            move || {
                let live = live.clone();
                let last = last.clone();
                rt::spawn_detached(async move {
                    let Some(rect) = page.rect().await else {
                        return;
                    };
                    if !live.get() {
                        return;
                    }
                    let bounds = WebViewerBounds {
                        x: rect.left.max(0.0),
                        y: rect.top.max(0.0),
                        width: rect.width.max(0.0),
                        height: rect.height.max(0.0),
                    };
                    if last.replace(Some(bounds)) == Some(bounds) {
                        return;
                    }
                    if let Err(err) = api().set_web_viewer_bounds(bounds).await {
                        LOG.warn(format_args!("setWebViewerBounds failed: {err}"));
                    }
                });
            }
        };
        measure();
        let timers = [120, 280, 500].map(|ms| rt::set_timeout(ms, measure.clone()));
        let stop_observing = dom::observe_resize(page, {
            let measure = measure.clone();
            move |_entries| measure()
        });
        let off = dom::listen(
            NodeRef::window(),
            "resize",
            ListenOptions::FRAME,
            move |_event| measure(),
        );
        move || {
            live.set(false);
            for timer in timers {
                rt::clear_timeout(timer);
            }
            stop_observing();
            off();
        }
    });

    let back_or_close = move |_: ()| {
        let can_go_back = state.peek().as_ref().is_some_and(|s| s.can_go_back);
        if can_go_back {
            act(WebViewerAction::Back);
        } else {
            close();
        }
    };

    let current = state();
    let current = current.as_ref();
    let shown = current
        .and_then(|s| s.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| title.clone());
    let status = if current.is_some_and(|s| s.failed == Some(true)) {
        t.t("webViewer.viewer.failed")
    } else if current.is_none_or(|s| s.loading) {
        t.t("webViewer.viewer.loading")
    } else {
        current.and_then(|s| s.host.clone()).unwrap_or_default()
    };
    let can_go_back = current.is_some_and(|s| s.can_go_back);
    let can_go_forward = current.is_some_and(|s| s.can_go_forward);
    let held: Option<WebViewerHeld> = current.and_then(|s| s.held.clone());
    let url = current.and_then(|s| s.url.clone()).unwrap_or_default();
    let hint = |button: HintButton, key: &str| Hint {
        button,
        label: t.t(key),
    };
    let hints = vec![
        hint(HintButton::B, "webViewer.hints.back"),
        hint(HintButton::Lb, "webViewer.hints.previous"),
        hint(HintButton::Rb, "webViewer.hints.next"),
        hint(HintButton::Dpad, "webViewer.hints.scroll"),
        hint(HintButton::X, "webViewer.hints.reload"),
        hint(HintButton::Y, "webViewer.hints.external"),
    ];

    // Rendered at the window's top level, not inside the game panel: the panel's entrance animation (will-change:
    // transform) would hold the viewer inside its box, below the library tabs and inset on every side.
    rsx! {
        Portal {
            Modal {
                size: ModalSize::Dialog,
                bare: true,
                scrim: true,
                close_on_backdrop: false,
                focus_key: VIEWER_FOCUS,
                preferred_child_focus_key: CLOSE_FOCUS,
                on_close: back_or_close,
                aria_label: t.tv("webViewer.viewer.label", translate_vars! { "title" => &title }),
                class: "web-viewer",
                ViewerActions {}
                ViewerCover {}
                div { class: "web-viewer__bar",
                    IconButton {
                        icon: rsx! { ArrowLeft {} },
                        aria_label: t.t("webViewer.viewer.back"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:back",
                        disabled: !can_go_back,
                        on_press: |_| act(WebViewerAction::Back),
                    }
                    IconButton {
                        icon: rsx! { ArrowRight {} },
                        aria_label: t.t("webViewer.viewer.forward"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:forward",
                        disabled: !can_go_forward,
                        on_press: |_| act(WebViewerAction::Forward),
                    }
                    IconButton {
                        icon: rsx! { RotateCw {} },
                        aria_label: t.t("webViewer.viewer.reload"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:reload",
                        on_press: |_| act(WebViewerAction::Reload),
                    }
                    div { class: "web-viewer__title",
                        span { class: "web-viewer__name", "{shown}" }
                        span { class: "web-viewer__host", role: "status", "{status}" }
                    }
                    IconButton {
                        icon: rsx! { ExternalLink {} },
                        aria_label: t.t("webViewer.viewer.external"),
                        variant: IconButtonVariant::Glass,
                        focus_key: "{VIEWER_FOCUS}:external",
                        on_press: |_| act(WebViewerAction::External),
                    }
                    IconButton {
                        icon: rsx! { X {} },
                        aria_label: t.t("webViewer.viewer.close"),
                        variant: IconButtonVariant::Glass,
                        focus_key: CLOSE_FOCUS,
                        on_press: move |_| close(),
                    }
                }
                if let Some(held) = held {
                    div { class: "web-viewer__held", role: "status",
                        span { class: "web-viewer__held-text",
                            {t.tv("webViewer.viewer.held", translate_vars! { "host" => held.host })}
                        }
                        Button {
                            focus_key: "{VIEWER_FOCUS}:held-open",
                            variant: ButtonVariant::Primary,
                            icon: rsx! { ExternalLink {} },
                            on_press: |_| act(WebViewerAction::OpenLink),
                            {t.t("webViewer.viewer.external")}
                        }
                        Button {
                            focus_key: "{VIEWER_FOCUS}:held-dismiss",
                            on_press: |_| act(WebViewerAction::DismissLink),
                            {t.t("webViewer.viewer.dismiss")}
                        }
                    }
                }
                div { "data-ref": "{page}", class: "web-viewer__page",
                    if is_mock() {
                        div { class: "web-viewer__preview",
                            strong { {t.t("webViewer.viewer.previewTitle")} }
                            span {
                                {t.tv("webViewer.viewer.preview", translate_vars! { "url" => url })}
                            }
                        }
                    }
                }
                // The viewer's buttons replace the game page's hints while it is open (detail.css .hints--web-viewer).
                ButtonHints { class: "hints--web-viewer", hints }
            }
        }
    }
}

/// Hides the page while anything else of PlayOut's is on top of the viewer (the system bar's Quick panel, a dialog
/// that opened by itself): the page is a native view nothing PlayOut draws can cover. Shown again once the viewer's
/// own layer is the top one.
#[component]
fn ViewerCover() -> Element {
    let layer_id = use_layer_id();
    use_effect_with(layer_id, |layer_id| {
        let layer_id = layer_id.clone();
        let sent = Cell::new(None::<bool>);
        let update = Rc::new(move || {
            let visible = top_layer() == layer_id;
            if sent.replace(Some(visible)) == Some(visible) {
                return;
            }
            rt::spawn_detached(async move {
                if let Err(err) = api().set_web_viewer_visible(visible).await {
                    LOG.warn(format_args!("setWebViewerVisible failed: {err}"));
                }
            });
        });
        let off = add_layer_listener({
            let update = update.clone();
            move || update()
        });
        update();
        off
    });
    rsx! {}
}

/// The controller's page buttons, on the panel's action layer (registered inside the Modal).
#[component]
fn ViewerActions() -> Element {
    let press = |action: WebViewerAction| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            act(action);
            true
        })
    };
    let line = |delta_y: f64| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            rt::spawn_detached(scroll(delta_y));
            true
        })
    };
    // A screenful up (-1) or down (1).
    let screenful = |direction: f64| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            rt::spawn_detached(async move {
                let height = dom::window_info()
                    .await
                    .map_or(0.0, |window| window.inner_height);
                let step = WEB_VIEWER_LINE_STEP.max(height * WEB_VIEWER_PAGE_SHARE);
                scroll(direction * step).await;
            });
            true
        })
    };
    use_action_handlers(
        [
            (ButtonAction::Lb, press(WebViewerAction::Back)),
            (ButtonAction::Rb, press(WebViewerAction::Forward)),
            (ButtonAction::X, press(WebViewerAction::Reload)),
            (ButtonAction::Y, press(WebViewerAction::External)),
            (ButtonAction::SectionPrev, line(-WEB_VIEWER_LINE_STEP)),
            (ButtonAction::SectionNext, line(WEB_VIEWER_LINE_STEP)),
            (ButtonAction::RsUp, screenful(-1.0)),
            (ButtonAction::RsDown, screenful(1.0)),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    rsx! {}
}
