//! The local player's `<audio>` element: the port of overlay/MusicAudio.tsx.

use dioxus::prelude::*;
use serde::Deserialize;
use serde_json::json;

use super::music::{audio_volume, track_url};
use super::music_player::{current_path, use_music_player, MUSIC_PLAYER};
use crate::assets::media_url;
use crate::dom::{self, use_node_ref, NodeRef};
use crate::i18n::t;
use crate::lib::log::{create_log, Log};
use crate::react::use_effect_with;
use crate::rt;
use crate::state::settings::use_settings_store;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-audio");

// PORT-NOTE: `play()`, `pause()`, `load()`, `volume`, `muted` and `currentTime` exist only on the element itself, so
// each of the scripts below is what one effect of the original did to it.

// DOM-JS: the track the element is on; `args.src` null: none.
const SET_TRACK_JS: &str = r#"
const audio = po.node(args.el);
if (!audio) return;
if (args.src === null) {
  audio.removeAttribute('src');
  audio.load();
} else {
  audio.src = args.src;
}
"#;

// DOM-JS: start playing (from the beginning with `args.restart`); answers how `play()` ended.
const PLAY_JS: &str = r#"
const audio = po.node(args.el);
if (!audio) return { aborted: false, error: null };
if (args.restart) audio.currentTime = 0;
try {
  await audio.play();
  return { aborted: false, error: null };
} catch (err) {
  return {
    aborted: err instanceof DOMException && err.name === 'AbortError',
    error: String(err)
  };
}
"#;

// DOM-JS: pause.
const PAUSE_JS: &str = r#"
const audio = po.node(args.el);
if (audio) audio.pause();
"#;

// DOM-JS: the volume (0-1).
const SET_VOLUME_JS: &str = r#"
const audio = po.node(args.el);
if (audio) audio.volume = args.volume;
"#;

// DOM-JS: muted or not.
const SET_MUTED_JS: &str = r#"
const audio = po.node(args.el);
if (audio) audio.muted = args.muted;
"#;

/// How `HTMLMediaElement.play()` ended.
#[derive(Debug, Deserialize)]
struct PlayAnswer {
    /// Rejected with AbortError.
    aborted: bool,
    /// What it was rejected with; None: it plays.
    error: Option<String>,
}

/// `audio.play()`: Err with what it was rejected with.
async fn play(audio: NodeRef, restart: bool) -> Result<(), PlayAnswer> {
    match dom::js::<PlayAnswer>(PLAY_JS, json!({ "el": audio, "restart": restart })).await {
        Some(answer) if answer.error.is_some() => Err(answer),
        _ => Ok(()),
    }
}

/// The one `<audio>` element of the local player. Mounted at the overlay app's root (never inside a tab), so it keeps
/// playing while the overlay is closed or another tab is shown.
#[component]
pub fn MusicAudio() -> Element {
    let audio = use_node_ref();
    let path = use_music_player(current_path);
    let playing = use_music_player(|s| s.playing);
    let volume = use_settings_store(|s| s.settings.as_ref().map_or(0.6, |s| s.music.volume));
    let muted = use_settings_store(|s| s.settings.as_ref().is_some_and(|s| s.music.muted));

    use_effect_with(path.clone(), move |path| {
        let src = path.as_deref().map(|path| media_url(&track_url(path)));
        dom::js_run(SET_TRACK_JS, json!({ "el": audio, "src": src }));
    });

    use_effect_with((path.clone(), playing), move |(path, playing)| {
        let Some(path) = path.clone() else {
            return;
        };
        if !*playing {
            dom::js_run(PAUSE_JS, json!({ "el": audio }));
            return;
        }
        rt::spawn_detached(async move {
            if let Err(answer) = play(audio, false).await {
                // A pause() racing the load rejects play() with AbortError: not a failure.
                if answer.aborted {
                    return;
                }
                LOG.error(format_args!(
                    "could not play {path}: {}",
                    answer.error.unwrap_or_default()
                ));
                MUSIC_PLAYER.set_playing(false);
            }
        });
    });

    use_effect_with(volume, move |volume| {
        dom::js_run(
            SET_VOLUME_JS,
            json!({ "el": audio, "volume": audio_volume(*volume) }),
        );
    });

    use_effect_with(muted, move |muted| {
        dom::js_run(SET_MUTED_JS, json!({ "el": audio, "muted": muted }));
    });

    let on_ended = move |_| {
        let before = MUSIC_PLAYER.with(current_path);
        MUSIC_PLAYER.next();
        // A one-track queue stays on the same path, so the effects above do not run again: start it over here.
        let Some(before) = before else {
            return;
        };
        if MUSIC_PLAYER.with(current_path).as_ref() == Some(&before) {
            rt::spawn_detached(async move {
                if let Err(answer) = play(audio, true).await {
                    LOG.error(format_args!(
                        "could not replay {before}: {}",
                        answer.error.unwrap_or_default()
                    ));
                }
            });
        }
    };
    let on_error = move |_| {
        let Some(path) = &path else {
            return;
        };
        LOG.warn(format_args!("track failed to load: {path}"));
        UI_STORE.toast(&t("overlay.music.playFailed"), Some(ToastKind::Error), None);
        MUSIC_PLAYER.set_playing(false);
    };
    rsx! {
        audio {
            "data-ref": "{audio}",
            preload: "auto",
            onended: on_ended,
            onerror: on_error,
        }
    }
}
