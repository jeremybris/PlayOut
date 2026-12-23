//! The Music tab's "Now playing": the port of overlay/NowPlaying.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::overlay::{MediaAction, MediaSession, MediaSessionStatus};

use super::parts::OverlayGroup;
use super::text::app_name;
use super::use_polling::use_polling;
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::icon_button::{IconButton, IconButtonSize};
use crate::i18n::use_t;
use crate::icons::{Music2, Pause, Play, SkipBack, SkipForward};
use crate::lib::log::{create_log, Log};
use crate::react::use_unmount;
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-media");
const MEDIA_INTERVAL_MS: u64 = 2000;

/// What Windows is playing (any app), read every 2 s while the Music tab is shown and the overlay open, with
/// previous / play-pause / next.
#[component]
pub fn NowPlaying(active: bool) -> Element {
    let mut session = use_signal(|| None::<MediaSession>);
    let mut loaded = use_signal(|| false);
    let t = use_t();
    // PORT-NOTE: React ignored a `setSession` after the unmount; a signal of an unmounted component is gone.
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let alive = alive.clone();
        move || alive.set(false)
    });

    let refresh = {
        let alive = alive.clone();
        move || {
            let alive = alive.clone();
            rt::spawn_detached(async move {
                let read = api().get_media_session().await.unwrap_or_else(|err| {
                    LOG.error(format_args!("getMediaSession failed: {err}"));
                    None
                });
                if alive.get() {
                    if *session.peek() != read {
                        session.set(read);
                    }
                    if !*loaded.peek() {
                        loaded.set(true);
                    }
                }
            });
        }
    };
    use_polling(refresh, MEDIA_INTERVAL_MS, active);

    let control = use_callback({
        let t = t.clone();
        move |action: MediaAction| {
            let alive = alive.clone();
            let t = t.clone();
            rt::spawn_detached(async move {
                match api().media_control(action).await {
                    Ok(next) => {
                        if alive.get() {
                            session.set(next);
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("mediaControl({action}) failed: {err}"));
                        UI_STORE.toast(
                            &t.t("overlay.media.noAnswer"),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            });
        }
    });

    let session = session();
    let playing = session
        .as_ref()
        .is_some_and(|session| session.status == MediaSessionStatus::Playing);
    let (toggle_icon, toggle_label) = if playing {
        (rsx! { Pause {} }, t.t("overlay.media.pause"))
    } else {
        (rsx! { Play {} }, t.t("overlay.media.play"))
    };
    let art = session
        .as_ref()
        .and_then(|session| session.art.as_deref())
        .filter(|art| !art.is_empty())
        .map(media_url);
    let title = match &session {
        Some(session) if session.title.is_empty() => t.t("overlay.media.unknownTitle"),
        Some(session) => session.title.clone(),
        None if loaded() => t.t("overlay.media.nothing"),
        None => "…".to_string(),
    };
    rsx! {
        OverlayGroup { title: t.t("overlay.media.title"),
            div { class: "ov-now",
                div { class: "ov-now__art",
                    if let Some(art) = art {
                        img { src: "{art}", alt: "" }
                    } else {
                        Music2 { aria_hidden: "true" }
                    }
                }
                div { class: "ov-now__text",
                    span { class: "ov-now__title u-truncate", "{title}" }
                    if let Some(session) = &session {
                        span { class: "ov-now__artist u-truncate", {artist_line(session)} }
                        span { class: "ov-now__app u-truncate", {app_name(&session.app)} }
                    } else {
                        span { class: "ov-now__artist", {t.t("overlay.media.anyApp")} }
                    }
                }
            }
            if let Some(session) = &session {
                div { class: "ov-transport",
                    IconButton {
                        focus_key: "overlay:media:previous",
                        icon: rsx! { SkipBack {} },
                        aria_label: t.t("overlay.media.previous"),
                        disabled: !session.can_previous,
                        on_press: move |_: ()| control.call(MediaAction::Previous),
                    }
                    IconButton {
                        focus_key: "overlay:media:toggle",
                        size: IconButtonSize::Lg,
                        icon: toggle_icon,
                        aria_label: toggle_label,
                        on_press: move |_: ()| control.call(MediaAction::Toggle),
                    }
                    IconButton {
                        focus_key: "overlay:media:next",
                        icon: rsx! { SkipForward {} },
                        aria_label: t.t("overlay.media.next"),
                        disabled: !session.can_next,
                        on_press: move |_: ()| control.call(MediaAction::Next),
                    }
                }
            }
        }
    }
}

/// 'Artist · Album', without the part that is not known.
fn artist_line(session: &MediaSession) -> String {
    [session.artist.as_str(), session.album.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}
