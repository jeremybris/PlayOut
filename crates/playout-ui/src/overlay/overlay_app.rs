//! The overlay window's app: the port of overlay/OverlayApp.tsx (its overlay.css is part of the bundled styles).

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::peerparty::{peer_party_for_overlay, PeerPartyOverlayTarget};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use super::display_tab::DisplayTab;
use super::friends_tab::FriendsTab;
use super::ingame::is_ingame_overlay;
use super::music_audio::MusicAudio;
use super::music_player::on_game_started;
use super::overlay_header::OverlayHeader;
use super::overlay_modals::OverlayModals;
use super::overlay_rail::OverlayRail;
use super::overlay_store::{rail_tabs, use_overlay_store, OverlayTab, OVERLAY_STORE};
use super::peer_party_tab::PeerPartyTab;
use super::power_tab::PowerTab;
use super::running_game::{use_running_game, use_running_game_sync, RUNNING_GAME_STORE};
use super::settings_tab::SettingsTab;
use super::shared::{close_overlay, rail_key, tab_label, PANEL_FOCUS_KEY, RAIL_FOCUS_KEY};
use super::tabs::{DownloadsTab, MusicTab, PerformanceTab};
use crate::api::client::{api, is_mock};
use crate::api_ctx;
use crate::assets::media_url;
use crate::components::toast::ToastHost;
use crate::dom;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::i18n::use_t;
use crate::input::actions::{ActionHandler, ActionHandlers, ActionSource, ButtonAction};
use crate::input::focus::{
    is_focus_within, set_focus, use_focusable, FocusContext, UseFocusableConfig,
};
use crate::input::gamepad::{create_overlay_pad_source, set_gamepad_source, GamepadSource};
use crate::input::init_input;
use crate::lib::log::{create_log, Log};
use crate::react::{cleanup, no_cleanup, noop_unsubscribe, use_effect_with, use_mount};
use crate::rt;
use crate::state::install_queue::INSTALL_QUEUE_STORE;
use crate::state::installs::INSTALLS_STORE;
use crate::state::peerparty::{refresh_peer_party_session, use_peer_party_session};
use crate::state::settings::SETTINGS_STORE;
use crate::state::system::SYSTEM_STORE;

const LOG: Log = create_log("overlay-app");

/// The settings, then everything the overlay shows (events keep it current afterwards).
async fn initial_load() {
    SETTINGS_STORE.load().await;
    futures::join!(
        SYSTEM_STORE.refresh(),
        // The Downloads tab: the queue and the active store install's progress (events keep both current).
        INSTALL_QUEUE_STORE.refresh(),
        INSTALLS_STORE.refresh(),
        OVERLAY_STORE.refresh_performance(),
        async {
            match api().get_overlay_state().await {
                Ok(state) => OVERLAY_STORE.set_overlay_state(state),
                Err(err) => LOG.error(format_args!("initial load failed: {err}")),
            }
        }
    );
}

/// The overlay window's app (docs/home-overlay.md), mounted instead of App when the page has `?overlay=1`. The window
/// is transparent: the panel and the dim over the game are drawn here. It stays loaded while hidden, so the local
/// music player keeps playing; everything that polls stops while the overlay is closed.
///
/// With `&ingame=1` it is the in-game overlay's offscreen page (overlay/ingame.rs): the pads come from PlayOut
/// ('overlay:pad'), and it has no music player of its own.
///
/// Neither page loads the library: they hold only the running game (overlay/running_game.rs), asked for once the
/// running game is known (the overlay state, the session or the performance status below).
#[component]
pub fn OverlayApp() -> Element {
    let open = use_overlay_store(|s| s.open);
    let ingame = is_ingame_overlay();

    use_mount(move || {
        // Before the input starts: the in-game page is never focused, so it is handed no pads.
        let pad_source = ingame.then(|| create_overlay_pad_source(api()));
        if let Some(pad_source) = &pad_source {
            let source: Rc<dyn GamepadSource> = pad_source.clone();
            set_gamepad_source(Some(source));
        }
        let stop_input = init_input();
        rt::spawn_detached(initial_load());
        // settings.music.gameStart: the game's playlist when a game starts (the overlay window is the player; the
        // in-game page is not).
        let off_session = if ingame {
            noop_unsubscribe()
        } else {
            api_ctx::on(PlayOutEventName::SessionStarted, |event| {
                if let PlayOutEvent::SessionStarted(payload) = event {
                    rt::spawn_detached(on_game_started(payload.game_id.clone()));
                }
            })
        };
        move || {
            off_session();
            stop_input();
            if let Some(pad_source) = pad_source {
                set_gamepad_source(None);
                pad_source.dispose();
            }
        }
    });

    use_running_game_sync();

    // Each open: fresh readings, and focus on the panel's first control.
    use_effect_with(open, |open| {
        if !*open {
            return no_cleanup();
        }
        rt::spawn_detached(OVERLAY_STORE.refresh_performance());
        rt::spawn_detached(OVERLAY_STORE.refresh_display());
        rt::spawn_detached(SYSTEM_STORE.refresh());
        // 'library:changed' keeps the running game current; asked again here in case one was missed.
        rt::spawn_detached(RUNNING_GAME_STORE.reload());
        // 'peerparty:session' keeps the PeerParty entry current; asked again here in case one was missed.
        refresh_peer_party_session();
        // 'settings:changed' keeps the store current (state/settings.rs); reading them again here is the fallback
        // for an event missed while the window was being created.
        rt::spawn_detached(SETTINGS_STORE.load());
        // After the panel's focusables have registered (they mount with the open state).
        let cancel_frame = dom::request_animation_frame(|_now| set_focus(PANEL_FOCUS_KEY));
        cleanup(cancel_frame)
    });

    use_peer_party_rail();

    // B / Escape at the top level (drawers and dialogs are layers of their own and take B first).
    let back: ActionHandler = Rc::new(|_action: ButtonAction, _source: ActionSource| {
        close_overlay();
        true
    });
    let step = |delta: isize| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            step_tab(delta);
            true
        })
    };
    use_action_handlers(
        [
            (ButtonAction::Back, back),
            (ButtonAction::Lb, step(-1)),
            (ButtonAction::Rb, step(1)),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        Some(open),
    );

    rsx! {
        if !ingame {
            MusicAudio {}
        }
        if is_mock() {
            MockGame {}
        }
        if open {
            OverlayView {}
        } else if is_mock() {
            MockReopen {}
        }
        OverlayModals {}
        ToastHost {}
    }
}

/// LB / RB: the previous / next tab, with focus on its rail entry so the panel follows.
fn step_tab(delta: isize) {
    let (tab, peer_party) = OVERLAY_STORE.with(|s| (s.tab, s.peer_party));
    let tabs = rail_tabs(peer_party);
    // -1 for a tab the rail does not show, as `indexOf` answers.
    let index = tabs
        .iter()
        .position(|other| *other == tab)
        .map_or(-1, |index| index as isize);
    let next = tabs[(index + delta).rem_euclid(tabs.len() as isize) as usize];
    OVERLAY_STORE.set_tab(next);
    set_focus(&rail_key(next));
}

/// The rail's PeerParty entry (docs/home-overlay.md, "PeerParty"): shown in Friends' place while the game under the
/// overlay (or any game, when the overlay is over none) runs through PeerParty, following 'peerparty:session'. A
/// session starting or ending while the user is on one of the two moves them to the other, with the focus on its rail
/// entry (the panel or rail entry they were on is gone).
fn use_peer_party_rail() {
    let session = use_peer_party_session();
    let game_id = use_overlay_store(|s| s.game_id.clone());
    let program = use_overlay_store(|s| s.program.clone());
    let active = peer_party_for_overlay(
        session.as_ref(),
        &PeerPartyOverlayTarget {
            game_id: game_id.filter(|id| !id.is_empty()),
            program: program.filter(|program| !program.is_empty()),
        },
    );
    use_effect_with(active, |active| {
        let before = OVERLAY_STORE.with(|s| s.tab);
        let focus_on_tab = is_focus_within(RAIL_FOCUS_KEY) || is_focus_within(PANEL_FOCUS_KEY);
        OVERLAY_STORE.set_peer_party(*active);
        let (after, open) = OVERLAY_STORE.with(|s| (s.tab, s.open));
        if after == before || !open || !focus_on_tab {
            return no_cleanup();
        }
        // After the new rail entry has mounted.
        let cancel_frame = dom::request_animation_frame(move |_now| set_focus(&rail_key(after)));
        cleanup(cancel_frame)
    });
}

#[component]
fn OverlayView() -> Element {
    let tab = use_overlay_store(|s| s.tab);
    rsx! {
        div { class: "ov",
            div { class: "ov-dim", onclick: move |_| close_overlay(), aria_hidden: "true" }
            div { class: "ov-shell",
                OverlayRail {}
                OverlayPanel { tab }
            }
        }
    }
}

#[component]
fn OverlayPanel(tab: OverlayTab) -> Element {
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(PANEL_FOCUS_KEY.to_string()),
        track_children: Some(true),
        // Entering the panel (opening, or right from the rail) always starts at its first control.
        save_last_focused_child: Some(false),
        ..Default::default()
    });
    let t = use_t();
    let title = tab_label(&t, tab);
    let node = focusable.node;
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{node}",
                class: "ov-panel",
                role: "region",
                aria_label: "{title}",
                OverlayHeader { title: title.clone() }
                // Keyed by tab: a new tab starts scrolled to the top.
                for tab in [tab] {
                    div { key: "{tab}", class: "ov-panel__body",
                        match tab {
                            OverlayTab::Performance => rsx! { PerformanceTab { active: true } },
                            OverlayTab::Music => rsx! { MusicTab { active: true } },
                            OverlayTab::Display => rsx! { DisplayTab {} },
                            OverlayTab::Downloads => rsx! { DownloadsTab {} },
                            OverlayTab::Friends => rsx! { FriendsTab {} },
                            OverlayTab::Peerparty => rsx! { PeerPartyTab {} },
                            OverlayTab::Settings => rsx! { SettingsTab {} },
                            OverlayTab::Power => rsx! { PowerTab {} },
                        }
                    }
                }
            }
        }
    }
}

/// Browser preview only: the running game's art stands in for the game the real overlay window is transparent over,
/// so the dim and the panel's glass can be judged.
#[component]
fn MockGame() -> Element {
    let art = use_running_game()
        .and_then(|game| {
            let first_screenshot = game
                .media
                .screenshots
                .and_then(|screenshots| screenshots.into_iter().next());
            game.media.hero.or(first_screenshot)
        })
        .filter(|art| !art.is_empty());
    let Some(art) = art else {
        return rsx! {};
    };
    rsx! {
        img { class: "ov-mock-game", src: media_url(&art), alt: "" }
    }
}

/// Browser preview only (`?mock=1&overlay=1`): the real window is hidden when closed, the page is not.
#[component]
fn MockReopen() -> Element {
    rsx! {
        button {
            r#type: "button",
            class: "ov-mock-reopen",
            onclick: move |_| {
                rt::spawn_detached(async {
                    if let Err(err) = api().open_overlay().await {
                        LOG.error(format_args!("openOverlay failed: {err}"));
                    }
                });
            },
            "Open the overlay (mock)"
        }
    }
}
