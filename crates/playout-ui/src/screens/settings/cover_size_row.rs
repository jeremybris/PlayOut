//! Settings > Library > Cover size, with the covers it previews: the port of CoverSizeRow.tsx.

use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::cover_scale::{
    library_layout, LibraryLayoutInput, COVER_HEIGHT_U, COVER_SCALE_STEPS,
};
use playout_shared::translate_vars;

use super::cover_size::{
    preview_games, use_library_grid_size, LibraryGridSize, PREVIEW_COUNT, PREVIEW_LINGER_MS,
};
use super::cover_size_slider::CoverSizeSlider;
use crate::assets::media_url;
use crate::components::platform_badge::PlatformBadge;
use crate::cx;
use crate::dom::{
    self, ops, use_node_ref, Batch, DomRect, ElementMetrics, ListenOptions, NodeRef, ScrollBehavior,
};
use crate::i18n::use_t;
use crate::icons::{Gamepad2, ImageUpscale};
use crate::lib::media::cover_url;
use crate::react::*;
use crate::rt::{self, spawn, Timer};
use crate::state::library::use_library_store;

/// The preview's fade-out (settings.css .cover-size-preview), after which it is taken off the page.
const PREVIEW_EXIT_MS: u64 = 200;
/// Room kept between the preview and the edge of the settings pane, in px.
const PREVIEW_MARGIN: f64 = 8.0;

#[derive(Props, Clone, PartialEq)]
pub struct CoverSizeRowProps {
    /// settings.ui.library_cover_scale.
    pub value: f64,
    pub on_change: EventHandler<f64>,
    /// The slider track's focus key.
    #[props(into)]
    pub focus_key: String,
}

/// The Library's grid of `size` at the cover-size step `scale`.
fn layout_input(size: LibraryGridSize, scale: f64) -> LibraryLayoutInput {
    LibraryLayoutInput {
        width: size.width,
        unit: size.unit,
        gap: size.gap,
        scale,
    }
}

/// Settings > Library > Cover size: the label and description, the cover-size slider (its value the covers per row the
/// Library shows at this window's width), and while the player adjusts it (a part of it focused, the pointer over it, a
/// drag, or up to 1.5 s after the last change) a strip of covers from the library drawn at exactly the size the Library
/// will draw them (the step's fitted size, shared cover_scale library_layout). The strip floats over the rows above
/// or below the row (below it when the covers fit there, else on the side with more room); when the covers would be
/// cut off, the pane first scrolls the row up, smoothly, until they fit whole or it can scroll no further.
#[component]
pub fn CoverSizeRow(props: CoverSizeRowProps) -> Element {
    let CoverSizeRowProps {
        value,
        on_change,
        focus_key,
    } = props;
    let t = use_t();
    let grid = use_library_grid_size();
    let per_row = use_memo_with(grid, |grid| {
        COVER_SCALE_STEPS
            .iter()
            .map(|scale| library_layout(layout_input(*grid, *scale)).columns)
            .collect::<Vec<u32>>()
    });
    let layout = library_layout(layout_input(grid, value));
    let mut engaged = use_signal(|| false);
    let mut recent = use_signal(|| false);
    let mut linger_timer = use_ref(|| None::<Timer>);
    use_unmount(move || rt::clear_timeout(linger_timer.replace(None)));

    let change = use_callback(move |next: f64| {
        on_change.call(next);
        set_if_changed(&mut recent, true);
        rt::clear_timeout(linger_timer.replace(None));
        linger_timer.set(Some(rt::set_timeout(PREVIEW_LINGER_MS, move || {
            linger_timer.set(None);
            set_if_changed(&mut recent, false);
        })));
    });
    // The focus moving to another row hides the preview at once, so it never covers the row the player has moved to;
    // the wait after the last change is only for the pointer leaving the control.
    let engaged_change = use_callback(move |(next, focus_left): (bool, bool)| {
        set_if_changed(&mut engaged, next);
        if !focus_left {
            return;
        }
        rt::clear_timeout(linger_timer.replace(None));
        set_if_changed(&mut recent, false);
    });

    rsx! {
        div { class: "settings-row cover-size-row",
            span { class: "control__icon", ImageUpscale {} }
            div { class: "settings-row__text",
                span { class: "settings-row__label", {t.t("settingsLibrary.coverSize.label")} }
                span { class: "settings-row__desc", {t.t("settingsLibrary.coverSize.description")} }
            }
            div { class: "settings-row__actions",
                CoverSizeSlider {
                    value,
                    on_change: change,
                    focus_key: "{focus_key}",
                    per_row,
                    on_engaged_change: engaged_change,
                }
            }
            CoverSizePreview {
                scale: layout.effective_scale,
                columns: layout.columns,
                visible: engaged() || recent(),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Above,
    Below,
}

impl Side {
    const fn as_str(self) -> &'static str {
        match self {
            Side::Above => "above",
            Side::Below => "below",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    side: Side,
    /// The room on that side inside the settings pane, in px; the strip is clipped to it.
    room: f64,
    /// The covers do not fit that room whole: their cut-off bottom fades out.
    clipped: bool,
}

/// The floating strip of covers. Mounted only while shown (and for its fade-out): it fades and slides in. The library
/// is read only while it is mounted, so scans and metadata updates cost nothing while it is hidden.
///
/// `scale`: the fitted cover's width over 240u, as the Library's --library-cover-scale.
#[component]
fn CoverSizePreview(scale: f64, columns: u32, visible: bool) -> Element {
    // Mounted as soon as it is to be shown, and taken off the page once its fade-out has run. `entered` comes a frame
    // after mounting, so the closed state is drawn first and the opening animates.
    // PORT-NOTE: the original set `mounted` while rendering; here being visible counts as mounted and the effect
    // records it.
    let mut mounted = use_signal(|| visible);
    let mut entered = use_signal(|| false);
    use_effect_with(visible, move |visible| {
        if *visible {
            set_if_changed(&mut mounted, true);
            let cancel = dom::request_animation_frame(move |_| {
                set_if_changed(&mut entered, true);
            });
            return cleanup(cancel);
        }
        let timer = rt::set_timeout(PREVIEW_EXIT_MS, move || {
            set_if_changed(&mut entered, false);
            set_if_changed(&mut mounted, false);
        });
        cleanup(move || rt::clear_timeout(timer))
    });

    if !visible && !mounted() {
        return rsx! {};
    }
    rsx! {
        CoverSizePreviewPanel { scale, columns, open: visible && entered() }
    }
}

/// The panel's padding (settings.css --cover-preview-pad), in units of --u.
const PREVIEW_PAD_U: f64 = 24.0;

/// The settings pane that scrolls.
const PANE: &str = ".settings__content";

/// The height the whole strip needs at `scale`, in px. One --u in px comes from the padding (24u, which never
/// animates); the cards' own height may still be in transition.
fn needed_height(panel: &ElementMetrics, scale: f64) -> f64 {
    let pad = panel.padding_top;
    let u = pad / PREVIEW_PAD_U;
    let border = panel.offset_height - panel.client_height;
    COVER_HEIGHT_U * u * scale + 2.0 * pad + border
}

/// Where the strip goes: the row's box and the pane's, and the height it needs.
fn placement_in(row: &DomRect, pane: &DomRect, needed: f64) -> Placement {
    let above = (row.top - pane.top - PREVIEW_MARGIN).max(0.0);
    let below = (pane.bottom - row.bottom - PREVIEW_MARGIN).max(0.0);
    // Below when the whole strip fits there, else on the side with more room.
    let side = if below >= needed || below >= above {
        Side::Below
    } else {
        Side::Above
    };
    let room = match side {
        Side::Below => below,
        Side::Above => above,
    }
    .floor();
    Placement {
        side,
        room,
        // A px or so short (rounding) is not worth the fade over the covers' bottom.
        clipped: needed > room + 1.0,
    }
}

/// How far the pane scrolls so the strip fits below the row, or as far as it can; `None` when there is nothing to do.
fn scroll_to_fit(row: &DomRect, pane: &ElementMetrics, needed: f64) -> Option<f64> {
    let short = needed - (pane.rect.bottom - row.bottom - PREVIEW_MARGIN);
    if !(short > 1.0) {
        return None;
    }
    let can_scroll = pane.scroll_height - pane.client_height - pane.scroll_top;
    let headroom = row.top - pane.rect.top - PREVIEW_MARGIN;
    let delta = short.min(can_scroll).min(headroom).ceil();
    (delta > 0.0).then_some(delta)
}

/// Where the strip belongs now; `None` when it is not in the page.
async fn measure_placement(panel: NodeRef, scale: f64) -> Option<Placement> {
    let row = panel.parent();
    let mut batch = Batch::new();
    let panel_box = batch.push(panel, ops::metrics());
    let row_box = batch.push(row, ops::rect());
    let pane_box = batch.push(row.closest(PANE), ops::rect());
    let parent_box = batch.push(row.parent(), ops::rect());
    let done = batch.run().await?;
    let panel_box = done.get(panel_box)?;
    let row_box = done.get(row_box)?;
    let pane_box = done
        .get(pane_box)
        .or_else(|| done.get(parent_box))
        .unwrap_or(row_box);
    Some(placement_in(
        &row_box,
        &pane_box,
        needed_height(&panel_box, scale),
    ))
}

/// When the covers do not fit whole below the row, scroll the pane so they do (see `make_room` in the panel).
async fn scroll_row_up(panel: NodeRef, scale: f64, mut scrolling: CopyValue<bool>) {
    let row = panel.parent();
    let pane = row.closest(PANE);
    let mut batch = Batch::new();
    let panel_box = batch.push(panel, ops::metrics());
    let row_box = batch.push(row, ops::rect());
    let pane_box = batch.push(pane, ops::metrics());
    let Some(done) = batch.run().await else {
        return;
    };
    let (Some(panel_box), Some(row_box), Some(pane_box)) =
        (done.get(panel_box), done.get(row_box), done.get(pane_box))
    else {
        return;
    };
    let Some(delta) = scroll_to_fit(&row_box, &pane_box, needed_height(&panel_box, scale)) else {
        return;
    };
    let reduced = dom::match_media("(prefers-reduced-motion: reduce)").await;
    scrolling.set(true);
    let behavior = if reduced {
        ScrollBehavior::Auto
    } else {
        ScrollBehavior::Smooth
    };
    pane.scroll_by(0.0, delta, behavior);
}

/// The shown strip: placed on mount and whenever the pane scrolls, the window resizes or the size changes. Its height
/// is worked out from the new size rather than measured, as the cards are still growing or shrinking to it then.
///
/// PORT-NOTE: the page answers the measurements a moment later; until the first answer the strip is still in its closed
/// state (transparent), so its first place is not seen.
#[component]
fn CoverSizePreviewPanel(scale: f64, columns: u32, open: bool) -> Element {
    let t = use_t();
    let games = use_library_store(|s| s.games.clone());
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let picks = use_memo_with(games, |games| Rc::new(preview_games(games, None)));
    // Covers whose picture failed to load: drawn as the card shape, as GameCard does.
    let mut broken = use_signal(HashSet::<String>::new);

    let panel = use_node_ref();
    let mut placement = use_signal(|| None::<Placement>);
    // Whether the pane is on a scroll of ours.
    let mut scrolling = use_ref(|| false);

    // Callbacks: they read the newest `scale`, and their tasks belong to this component also when a listener or an
    // effect starts them.
    let place = use_callback(move |_: ()| {
        spawn(async move {
            if let Some(next) = measure_placement(panel, scale).await {
                set_if_changed(&mut placement, Some(next));
            }
        });
    });
    // When the covers do not fit whole below the row, the pane scrolls the row up (smoothly, once per size) until they
    // do, or as far as it can: whole covers are the point of the preview. Its scroll events then re-place the strip.
    // Quick size changes cut one smooth scroll short with the next, so once the pane comes to rest after a scroll of
    // ours, the room is checked again.
    let make_room = use_callback(move |_: ()| {
        spawn(scroll_row_up(panel, scale, scrolling));
    });
    let fit = use_callback(move |scale: f64| {
        spawn(async move {
            scroll_row_up(panel, scale, scrolling).await;
            if let Some(next) = measure_placement(panel, scale).await {
                set_if_changed(&mut placement, Some(next));
            }
        })
    });
    use_layout_effect_with(scale, move |scale| {
        let task = fit.call(*scale);
        move || task.cancel()
    });
    use_mount(move || {
        let pane = panel.closest(PANE);
        unsubscribe_all(vec![
            dom::listen(pane, "scroll", ListenOptions::FRAME, move |_| {
                place.call(())
            }),
            dom::listen(pane, "scrollend", ListenOptions::DEFAULT, move |_| {
                if scrolling.replace(false) {
                    make_room.call(());
                }
            }),
            dom::listen(
                NodeRef::window(),
                "resize",
                ListenOptions::FRAME,
                move |_| place.call(()),
            ),
        ])
    });

    let placement = placement();
    let side = placement.map_or(Side::Below, |placement| placement.side);
    let mut style = format!("--library-cover-scale: {scale};");
    if let Some(placement) = placement {
        style.push_str(&format!(" max-height: {}px;", placement.room));
    }
    rsx! {
        div {
            "data-ref": "{panel}",
            class: cx!(
                "cover-size-preview",
                format!("cover-size-preview--{}", side.as_str()),
                open.then_some("cover-size-preview--open"),
                placement.is_some_and(|p| p.clipped).then_some("cover-size-preview--clipped")
            ),
            style: "{style}",
            role: "img",
            aria_label: t.tv(
                "settingsLibrary.coverSize.preview",
                translate_vars! { "count" => columns },
            ),
            "data-testid": "cover-size-preview",
            div { class: "cover-size-preview__covers", aria_hidden: "true",
                if picks.is_empty() {
                    for i in 0..PREVIEW_COUNT {
                        div { key: "{i}", class: "card cover-size-preview__card",
                            div { class: "card__placeholder",
                                Gamepad2 { class: "card__placeholder-icon", aria_hidden: "true" }
                            }
                        }
                    }
                } else {
                    for game in picks.iter() {
                        div { key: "{game.id}", class: "card cover-size-preview__card",
                            if let Some(url) = cover_url(game).filter(|url| !broken.read().contains(url)) {
                                img {
                                    class: "card__cover",
                                    src: media_url(&url),
                                    alt: "",
                                    decoding: "async",
                                    draggable: "false",
                                    onerror: move |_| {
                                        broken.write().insert(url.clone());
                                    },
                                }
                            } else {
                                div { class: "card__placeholder",
                                    Gamepad2 { class: "card__placeholder-icon", aria_hidden: "true" }
                                }
                            }
                            PlatformBadge {
                                platform: platforms_by_id.get(&game.platform_id).cloned(),
                                icon: (!platforms_by_id.contains_key(&game.platform_id))
                                    .then(|| game.platform_id.clone()),
                                name: platforms_by_id
                                    .get(&game.platform_id)
                                    .map_or_else(|| game.platform_id.clone(), |p| p.name.clone()),
                                class: "card__badge",
                            }
                        }
                    }
                }
            }
        }
    }
}
