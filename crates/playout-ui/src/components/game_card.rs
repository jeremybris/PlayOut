//! The cover card and the "Add games" tile: the port of GameCard.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::art_sources::art_sources_configured;
use playout_shared::recomp_play::{playable_here, recomp_only_key, recomp_to_play};
use playout_shared::translate_vars;
use playout_shared::types::{Game, Platform};

use crate::assets::media_url;
use crate::components::platform_badge::{PlatformBadge, RecompBadge};
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{use_t, T};
use crate::icons::{Cast, Check, Download, Gamepad2, Hourglass, KeyRound, Pause, Plus};
use crate::input::focus::{set_focus, ArrowPressHandler, Direction, FocusDetails, FocusHandler};
use crate::lib::focus_keys::{add_games_tile_focus_key, card_focus_key};
use crate::lib::host::host;
use crate::lib::library::display_title;
use crate::lib::media::cover_url;
use crate::react::*;
use crate::rt;
use crate::state::downloads::{
    use_busy_recomp_source_id, use_card_download, CardDownload, CardDownloadKind, CardDownloadState,
};
use crate::state::install_queue::{
    is_installed_here, queue_place_text, use_queue_paused, use_queue_position,
};
use crate::state::settings::use_settings_store;
use crate::state::ui::{CoverMenu, UI_STORE};

/// Mouse hover dwell before a card takes focus (design 6.8: prevents focus skipping while crossing cards).
const CARD_HOVER_MS: u64 = 60;

#[derive(Props, Clone, PartialEq)]
pub struct GameCardProps {
    pub game: Game,
    /// The row the card sits in; part of the focus key (lib/focus_keys.rs card_focus_key).
    #[props(into)]
    pub row_id: String,
    /// Platform row for the badge; the badge falls back to the platform id's initial when omitted.
    #[props(default)]
    pub platform: Option<Platform>,
    /// A / Enter / click / tap.
    #[props(default)]
    pub on_select: Option<EventHandler<Game>>,
    /// Called after the card received focus (the ui store's focused_game_id is updated first).
    #[props(default)]
    pub on_focus: Option<EventHandler<Game>>,
    /// Return false to consume a direction before the focus engine moves.
    #[props(default)]
    pub on_arrow_press: Option<Callback<(Direction, Game), bool>>,
    /// Override the default focus key (card_focus_key(row_id, game.id)).
    #[props(default, into)]
    pub focus_key: Option<String>,
    /// Mark a favourite with the glow around its cover (default true).
    #[props(default = true)]
    pub show_favorite: bool,
    /// Copies of this game across stores (lib/copies.rs) when it stands for more than one: the count is drawn above
    /// the store badge, which shows the store of the copy this card is.
    #[props(default)]
    pub copies: Option<usize>,
    /// Another copy of the game this card stands for, the one being downloaded (Library: a copy the card does not
    /// show): the cover bar follows its progress, and the queue marker its place when the card's own copy is not
    /// queued.
    #[props(default, into)]
    pub progress_id: Option<String>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// 2:3 cover card (240x360u) with the platform badge bottom-right; scales 1.10 with a white/accent ring and shadow when
/// focused (design 2.5 / 6.3). Without a cover it shows a placeholder with the title. Focusing the card sets the ui
/// store's focused_game_id so the hero follows it. An uninstalled game (owned through a store account, or no longer
/// found by a rescan) is greyed with a "Not installed" marker; a game being downloaded is not greyed and draws a
/// progress bar with its percent along the bottom edge (state/downloads.rs; its own store subscriptions, so only that
/// card re-renders on a progress tick); a game waiting in the install queue carries its place there instead of the
/// marker (a pause glyph once paused). A component re-renders only when its props change (the original's `memo`): a
/// focus change re-renders the focused and blurred cards only (through use_focusable), never the hundreds of others in
/// the library.
#[component]
pub fn GameCard(props: GameCardProps) -> Element {
    let GameCardProps {
        game,
        row_id,
        platform,
        on_select,
        on_focus,
        on_arrow_press,
        focus_key,
        show_favorite,
        copies,
        progress_id,
        class,
    } = props;
    let game = Rc::new(game);
    let t = use_t();
    let cover = cover_url(&game);
    // The URL that failed to load; a new cover URL automatically gets another chance.
    let mut broken_url = use_signal(|| None::<String>);
    let shown_cover = cover
        .clone()
        .filter(|cover| broken_url.read().as_ref() != Some(cover));
    let title = display_title(&game);
    // No cover and no sign-in art source (SteamGridDB, ScreenScraper, IGDB, TheGamesDB) set up: the placeholder says
    // where covers come from. Not for a paired host's game (its art is the host's), nor before the settings load.
    let wants_cover = cover.is_none() && game.remote.is_none();
    let sign_in_for_cover = use_settings_store(move |s| {
        host().metadata_services
            && wants_cover
            && s.settings
                .as_deref()
                .is_some_and(|settings| !art_sources_configured(settings))
    });
    let installed_here = is_installed_here(Some(&game));
    // The bar along the bottom of the cover (state/downloads.rs): a tracked store install, a host ROM downloading to
    // this PC (Streaming), or the queue's active game before its first progress ("Starting", indeterminate). Read by
    // the card's id, then the copy being downloaded (progress_id), then the host copy a recompilation-only card
    // downloads its original from (that card is playable already, so it keeps its place in the list).
    let recomp_only = recomp_only_key(&game).is_some_and(|key| !key.is_empty());
    let recomp_source_id = use_busy_recomp_source_id(recomp_only.then_some(game.id.as_str()));
    let download = use_card_download(
        &game.id,
        installed_here,
        progress_id.as_deref(),
        recomp_source_id.as_deref(),
    );
    // 1 = next in the install queue; 0 (downloading now, the bar shows it) and None draw no badge.
    // An installed game of this PC is never treated as queued. The card's own place first, else the place of the copy
    // it stands for in the Library's Downloads part (progress_id): a waiting copy moves the card up, so the card shows
    // that copy's "Queued · Nth" marker (and its pause glyph).
    let own_position = use_queue_position(Some(&game.id), Some(installed_here));
    let copy_queue_id = progress_id
        .as_deref()
        .filter(|id| !id.is_empty() && *id != game.id);
    let copy_position = use_queue_position(
        if own_position.is_none() {
            copy_queue_id
        } else {
            None
        },
        None,
    );
    let queue_position = own_position.or(copy_position);
    let queue_id = if own_position.is_some() {
        Some(game.id.as_str())
    } else if copy_position.is_some() {
        copy_queue_id
    } else {
        None
    };
    // Paused in the queue: the marker shows a pause glyph (with the place of a waiting game).
    let paused = use_queue_paused(queue_id);

    // A favourite glows around its cover (components.css .card--favorite); nothing is drawn on the art itself.
    let favorite = show_favorite && game.favorite;
    let key = focus_key.unwrap_or_else(|| card_focus_key(&row_id, &game.id));
    let on_press = use_callback({
        let game = game.clone();
        move |_: ()| {
            if let Some(on_select) = on_select {
                on_select.call((*game).clone());
            }
        }
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(key.clone()),
        hover_delay_ms: Some(CARD_HOVER_MS),
        on_press: Some(on_press),
        on_focus: Some({
            let game = game.clone();
            let handler: FocusHandler = Rc::new(move |_layout, _details| {
                UI_STORE.set_focused_game(Some(&game.id));
                if let Some(on_focus) = on_focus {
                    on_focus.call((*game).clone());
                }
            });
            handler
        }),
        on_arrow_press: on_arrow_press.map(|on_arrow_press| {
            let game = game.clone();
            let handler: ArrowPressHandler = Rc::new(move |direction, _details| {
                on_arrow_press.call((direction, (*game).clone()))
            });
            handler
        }),
        ..Default::default()
    });

    let on_context_menu = {
        let key = key.clone();
        let game = game.clone();
        move |event: MouseEvent| {
            // Right click: the options menu Y opens for a controller (cover menu).
            event.prevent_default();
            let key = key.clone();
            let game_id = game.id.clone();
            // Focus this card first: the menu gives focus back to the card it opened on, not one focused earlier.
            set_focus(&key);
            rt::spawn_detached(async move {
                crate::spatial::idle().await;
                UI_STORE.set_cover_menu(Some(CoverMenu {
                    game_id,
                    focus_key: key,
                }));
            });
        }
    };

    let playable = playable_here(&game);
    let downloading = download.is_some();
    let recomp = recomp_to_play(&game).is_some_and(|id| !id.is_empty());
    let label = if favorite {
        t.tv(
            "components.gameCard.favourite",
            translate_vars! { "title" => &title },
        )
    } else {
        title.clone()
    };

    let marker = match queue_position {
        Some(place) if place > 0 => {
            let vars = translate_vars! { "place" => queue_place_text(place) };
            let queued_text = if paused {
                t.tv("components.gameCard.pausedInQueue", vars)
            } else {
                t.tv("components.gameCard.queued", vars)
            };
            rsx! {
                span {
                    class: "card__marker card__marker--queued",
                    aria_label: "{queued_text}",
                    title: "{queued_text}",
                    if paused {
                        Pause {}
                    } else {
                        Hourglass {}
                    }
                    span { "{place}" }
                }
            }
        }
        Some(_) if paused => {
            // The store install PlayOut cannot pause, marked paused (its bar keeps the store's progress).
            let text = t.t("components.gameCard.paused");
            rsx! {
                span { class: "card__marker", aria_label: "{text}", title: "{text}", Pause {} }
            }
        }
        _ => {
            if let Some(remote) = &game.remote {
                // A paired host's game (Streaming): it streams or downloads from there, so not "Not installed".
                let vars = translate_vars! { "host" => &remote.host_name };
                rsx! {
                    span {
                        class: "card__marker card__marker--remote",
                        aria_label: t.tv("components.gameCard.remoteLabel", vars.clone()),
                        title: t.tv("components.gameCard.remoteTitle", vars),
                        Cast {}
                    }
                }
            } else if !playable {
                let text = t.t("components.gameCard.notInstalled");
                rsx! {
                    span { class: "card__marker", aria_label: "{text}", title: "{text}", Download {} }
                }
            } else {
                rsx! {}
            }
        }
    };

    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!(
                "card",
                (!playable).then_some("card--uninstalled"),
                downloading.then_some("card--downloading"),
                favorite.then_some("card--favorite"),
                class
            ),
            role: "button",
            aria_label: "{label}",
            "data-favorite": favorite.then_some("true"),
            "data-game-id": "{game.id}",
            "data-card-key": "{key}",
            oncontextmenu: on_context_menu,
            ..control.props,
            if let Some(cover) = shown_cover {
                img {
                    class: "card__cover",
                    src: media_url(&cover),
                    alt: "",
                    loading: "lazy",
                    decoding: "async",
                    draggable: "false",
                    onerror: move |_| broken_url.set(Some(cover.clone())),
                }
            } else {
                div { class: "card__placeholder",
                    Gamepad2 { class: "card__placeholder-icon", aria_hidden: "true" }
                    if sign_in_for_cover {
                        span {
                            class: "card__placeholder-notice",
                            title: t.t("components.gameCard.coverSignInTitle"),
                            "data-testid": "cover-sign-in",
                            KeyRound { aria_hidden: "true" }
                            span { {t.t("components.gameCard.coverSignIn")} }
                        }
                    }
                    span { class: "card__placeholder-title", "{title}" }
                }
            }
            if game.completed == Some(true) {
                span {
                    class: "card__completed",
                    aria_label: t.t("components.gameCard.completed"),
                    title: t.t("components.gameCard.completed"),
                    Check { stroke_width: 3.0 }
                }
            }
            {marker}
            // A recompilation of it is installed: the Recomp badge stands in for the platform's.
            if recomp {
                RecompBadge { class: "card__badge" }
            } else {
                PlatformBadge {
                    platform: platform.clone(),
                    icon: platform.is_none().then(|| game.platform_id.clone()),
                    name: platform.as_ref().map_or_else(|| game.platform_id.clone(), |p| p.name.clone()),
                    class: "card__badge",
                }
            }
            if let Some(copies) = copies.filter(|copies| *copies > 1) {
                span {
                    class: "card__copies",
                    aria_label: t.tv("components.gameCard.copies", translate_vars! { "count" => copies }),
                    title: t.tv("components.gameCard.copies", translate_vars! { "count" => copies }),
                    "{copies}"
                }
            }
            if let Some(download) = download {
                CardProgress { download }
            }
        }
    }
}

/// The label of a cover bar: what the download is doing, in the language shown.
fn progress_label(download: &CardDownload, t: &T) -> String {
    let store_message = || {
        if download.kind == CardDownloadKind::Store {
            download.message.clone()
        } else {
            None
        }
    };
    match download.state {
        CardDownloadState::Starting => t.t("components.gameCard.starting"),
        CardDownloadState::Paused => t.t("components.gameCard.paused"),
        CardDownloadState::Downloading => {
            store_message().unwrap_or_else(|| t.t("components.gameCard.downloading"))
        }
        CardDownloadState::Installing | CardDownloadState::Done => {
            if download.kind == CardDownloadKind::Store {
                store_message().unwrap_or_else(|| t.t("components.gameCard.installing"))
            } else {
                t.t("components.gameCard.downloading")
            }
        }
    }
}

/// The download bar along the bottom of a cover: filled to the percent (indeterminate while unknown), muted while
/// paused, with the percent at its right end (hidden on small covers, components.css).
#[component]
fn CardProgress(download: CardDownload) -> Element {
    let t = use_t();
    let percent = download.percent;
    let label = progress_label(&download, &t);
    // Never negative (clamped to 0-100), so `round` is Math.round.
    let rounded = percent.map(|percent| percent.round() as i64);
    let text = match rounded {
        None => label.clone(),
        Some(rounded) => t.tv(
            "components.gameCard.progressPercent",
            translate_vars! { "label" => &label, "percent" => rounded },
        ),
    };
    rsx! {
        span {
            class: cx!(
                "card__progress",
                percent.is_none().then_some("card__progress--indeterminate"),
                (download.state == CardDownloadState::Paused).then_some("card__progress--paused")
            ),
            style: percent.map(|percent| format!("--p: {percent};")),
            role: "progressbar",
            aria_label: "{label}",
            aria_valuetext: "{text}",
            title: "{text}",
            aria_valuenow: percent.map(|percent| percent.to_string()),
            aria_valuemin: "0",
            aria_valuemax: "100",
            if let Some(rounded) = rounded {
                span { class: "card__progress-text", aria_hidden: "true",
                    {t.tv("components.gameCard.percent", translate_vars! { "percent" => rounded })}
                }
            }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct AddGamesTileProps {
    /// The row the tile sits in; the focus key is add_games_tile_focus_key(row_id).
    #[props(into)]
    pub row_id: String,
    pub on_select: EventHandler<()>,
    #[props(default, into)]
    pub label: Option<String>,
    #[props(default)]
    pub auto_focus: bool,
    /// Return false to consume a direction before the focus engine moves.
    #[props(default)]
    pub on_arrow_press: Option<Callback<Direction, bool>>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// The dashed "Add games" tile (design 6.10), card-sized so it sits in a Row like a GameCard.
#[component]
pub fn AddGamesTile(props: AddGamesTileProps) -> Element {
    let t = use_t();
    let text = props
        .label
        .unwrap_or_else(|| t.t("components.gameCard.addGames"));
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(add_games_tile_focus_key(&props.row_id)),
        hover_delay_ms: Some(CARD_HOVER_MS),
        on_press: Some(props.on_select),
        on_arrow_press: props.on_arrow_press.map(|on_arrow_press| {
            let handler: ArrowPressHandler =
                Rc::new(move |direction, _details| on_arrow_press.call(direction));
            handler
        }),
        ..Default::default()
    });
    let focus_self = control.focus_self;
    let auto_focus = props.auto_focus;
    // On mount only.
    use_mount(move || {
        if auto_focus {
            focus_self.call(FocusDetails::default());
        }
    });
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("card", "card--tile", props.class),
            role: "button",
            aria_label: "{text}",
            ..control.props,
            Plus { aria_hidden: "true" }
            span { "{text}" }
        }
    }
}
