//! The Music tab's local player: the port of overlay/LocalMusic.tsx.

use dioxus::prelude::*;
use playout_shared::overlay::MusicTrack;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameUserDataPatch, GameUserPatch, MusicSettingsPatch, SettingsPatch,
};

use super::music::{add_to_playlist, remove_from_playlist, track_for};
use super::music_player::{current_path, use_music_player, MUSIC_PLAYER};
use super::parts::OverlayGroup;
use super::running_game::{use_running_game, RUNNING_GAME_STORE};
use crate::api::client::api;
use crate::components::button::Button;
use crate::components::icon_button::{IconButton, IconButtonSize, IconButtonVariant};
use crate::components::menu_item::MenuItem;
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::i18n::{use_t, T};
use crate::icons::{FolderOpen, ListMinus, ListPlus, Pause, Play, Shuffle, SkipBack, SkipForward};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::react::use_effect_with;
use crate::rt;
use crate::state::settings::{use_settings_store, SETTINGS_STORE};
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-local-music");

/// Rows drawn at most: every row is a focusable, and a folder of thousands would slow the focus engine down.
const MAX_ROWS: usize = 200;

/// Local music: the folder's tracks, the player's controls and the running game's playlist.
#[component]
pub fn LocalMusic() -> Element {
    let folder_setting = use_settings_store(|s| {
        s.settings
            .as_ref()
            .and_then(|settings| settings.music.folder.clone())
            .filter(|folder| !folder.is_empty())
    });
    let loaded = use_music_player(|s| s.loaded);
    let loading = use_music_player(|s| s.loading);
    let t = use_t();

    // A new folder (chosen here or in Settings) is listed again.
    use_effect_with(folder_setting.clone(), |folder| {
        if folder.is_some() {
            rt::spawn_detached(MUSIC_PLAYER.load_library());
        }
    });

    if folder_setting.is_none() {
        let choose = {
            let t = t.clone();
            move |_: ()| choose_folder(t.clone())
        };
        return rsx! {
            OverlayGroup { title: t.t("overlay.music.title"),
                p { class: "ov-hint", {t.t("overlay.music.intro")} }
                Button {
                    focus_key: "overlay:music:choose",
                    icon: rsx! { FolderOpen {} },
                    on_press: choose,
                    {t.t("overlay.music.choose")}
                }
            }
        };
    }
    rsx! {
        OverlayGroup {
            title: t.t("overlay.music.title"),
            aside: loading.then(|| rsx! { Spinner { size: SpinnerSize::Sm } }),
            Transport {}
            GamePlaylist {}
            if loaded {
                TrackList {}
            }
        }
    }
}

fn choose_folder(t: T) {
    rt::spawn_detached(async move {
        match api().choose_music_folder().await {
            Ok(folder) => {
                if let Some(folder) = folder.filter(|folder| !folder.is_empty()) {
                    SETTINGS_STORE
                        .update(SettingsPatch {
                            music: Some(MusicSettingsPatch {
                                folder: Some(Some(folder)),
                                ..Default::default()
                            }),
                            ..Default::default()
                        })
                        .await;
                }
            }
            Err(err) => {
                LOG.error(format_args!("chooseMusicFolder failed: {err}"));
                UI_STORE.toast(
                    &t.t("overlay.music.chooseFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
    });
}

/// The current track and previous / play-pause / next / shuffle.
#[component]
fn Transport() -> Element {
    let path = use_music_player(current_path);
    let by_path = use_music_player(|s| s.by_path.clone());
    let playing = use_music_player(|s| s.playing);
    let shuffle = use_music_player(|s| s.shuffle);
    let t = use_t();
    let (toggle_icon, toggle_label) = if playing {
        (rsx! { Pause {} }, t.t("overlay.media.pause"))
    } else {
        (rsx! { Play {} }, t.t("overlay.media.play"))
    };
    let track = path.map(|path| track_for(&path, &by_path));
    let title = match &track {
        Some(track) => track.title.clone(),
        None => t.t("overlay.music.notPlaying"),
    };
    let folder = track
        .as_ref()
        .map(|track| track.folder.clone())
        .filter(|folder| !folder.is_empty());
    rsx! {
        div { class: "ov-local",
            div { class: "ov-local__text",
                span { class: "ov-local__title u-truncate", "{title}" }
                if let Some(folder) = folder {
                    span { class: "ov-local__folder u-truncate", "{folder}" }
                }
            }
            div { class: "ov-transport ov-transport--sm",
                IconButton {
                    focus_key: "overlay:music:previous",
                    size: IconButtonSize::Sm,
                    icon: rsx! { SkipBack {} },
                    aria_label: t.t("overlay.music.previous"),
                    disabled: track.is_none(),
                    on_press: move |_: ()| MUSIC_PLAYER.previous(),
                }
                IconButton {
                    focus_key: "overlay:music:toggle",
                    icon: toggle_icon,
                    aria_label: toggle_label,
                    on_press: move |_: ()| MUSIC_PLAYER.toggle(),
                }
                IconButton {
                    focus_key: "overlay:music:next",
                    size: IconButtonSize::Sm,
                    icon: rsx! { SkipForward {} },
                    aria_label: t.t("overlay.music.next"),
                    disabled: track.is_none(),
                    on_press: move |_: ()| MUSIC_PLAYER.next(),
                }
                IconButton {
                    focus_key: "overlay:music:shuffle",
                    size: IconButtonSize::Sm,
                    icon: rsx! { Shuffle {} },
                    aria_label: t.t("overlay.music.shuffle"),
                    active: Some(shuffle),
                    on_press: move |_: ()| MUSIC_PLAYER.set_shuffle(!shuffle),
                }
            }
        }
    }
}

/// Save the game's playlist and keep the overlay's copy of the game (overlay/running_game.rs) in step.
// PORT-NOTE: the original's `useSavePlaylist` only bound the stores' actions and `t`; the translator is passed here.
fn save_playlist(t: T, game_id: String, playlist: Vec<String>) {
    rt::spawn_detached(async move {
        let patch = GameUserPatch {
            user: Some(GameUserDataPatch {
                playlist: Some((!playlist.is_empty()).then_some(playlist)),
                ..Default::default()
            }),
            ..Default::default()
        };
        match api().update_game(&game_id, patch).await {
            Ok(game) => RUNNING_GAME_STORE.apply_game(game),
            Err(err) => {
                LOG.error(format_args!("updateGame({game_id}) playlist failed: {err}"));
                UI_STORE.toast(
                    &t.t("overlay.music.saveFailed"),
                    Some(ToastKind::Error),
                    None,
                );
            }
        }
    });
}

/// "Play <game>'s playlist" with its track count.
#[component]
fn GamePlaylist() -> Element {
    let game = use_running_game();
    let t = use_t();
    let Some(game) = game else {
        return rsx! {};
    };
    let title = display_title(&game).to_string();
    let playlist = game.user.playlist.unwrap_or_default();
    let text = if playlist.is_empty() {
        t.tv(
            "overlay.music.noPlaylist",
            translate_vars! { "title" => title },
        )
    } else {
        t.tv(
            "overlay.music.playlist",
            translate_vars! { "title" => title, "count" => playlist.len() as i64 },
        )
    };
    rsx! {
        div { class: "ov-playlist",
            span { class: "ov-playlist__text u-truncate", "{text}" }
            if !playlist.is_empty() {
                Button {
                    focus_key: "overlay:music:playlist",
                    icon: rsx! { Play {} },
                    on_press: move |_: ()| MUSIC_PLAYER.play_queue(playlist.clone(), 0, true),
                    {t.t("overlay.music.playPlaylist")}
                }
            }
        }
    }
}

/// The folder's tracks: press one to play the folder from it; + / − add it to or remove it from the game's playlist.
#[component]
fn TrackList() -> Element {
    let tracks = use_music_player(|s| s.tracks.clone());
    let path = use_music_player(current_path);
    let game = use_running_game();
    let t = use_t();

    if tracks.is_empty() {
        return rsx! {
            p { class: "ov-hint", {t.t("overlay.music.noFiles")} }
        };
    }
    let playlist = game.as_ref().map(|game: &Game| {
        (
            game.id.clone(),
            game.user.playlist.clone().unwrap_or_default(),
        )
    });
    let more = tracks.len().saturating_sub(MAX_ROWS);
    rsx! {
        div { class: "ov-tracks", role: "list",
            for (i, track) in tracks.iter().take(MAX_ROWS).cloned().enumerate() {
                TrackRow {
                    key: "{track.path}",
                    playing: path.as_deref() == Some(track.path.as_str()),
                    in_playlist: playlist.as_ref().map(|(_, playlist)| playlist.contains(&track.path)),
                    on_play: {
                        let tracks = tracks.clone();
                        move |_: ()| {
                            let paths = tracks.iter().map(|t| t.path.clone()).collect();
                            MUSIC_PLAYER.play_queue(paths, i, true);
                        }
                    },
                    on_playlist: {
                        let t = t.clone();
                        let path = track.path.clone();
                        let playlist = playlist.clone();
                        move |add: bool| {
                            let Some((game_id, playlist)) = &playlist else {
                                return;
                            };
                            let next = if add {
                                add_to_playlist(Some(playlist), &path)
                            } else {
                                remove_from_playlist(Some(playlist), &path)
                            };
                            save_playlist(t.clone(), game_id.clone(), next);
                        }
                    },
                    track,
                }
            }
            if more > 0 {
                p { class: "ov-hint",
                    {t.tv("overlay.music.more", translate_vars! { "count" => more as i64 })}
                }
            }
        }
    }
}

#[component]
fn TrackRow(
    track: MusicTrack,
    playing: bool,
    /// Whether the running game's playlist has the track; None: no game runs, so there is no playlist button.
    // PORT-NOTE: the original left `onPlaylist` out without a game; a handler here is always there.
    in_playlist: Option<bool>,
    on_play: EventHandler<()>,
    /// Add to (true) or remove from (false) the playlist.
    on_playlist: EventHandler<bool>,
) -> Element {
    let t = use_t();
    let trailing = (!track.folder.is_empty()).then(|| {
        rsx! {
            span { class: "ov-track__folder", "{track.folder}" }
        }
    });
    let playlist_button = in_playlist.map(|in_playlist| {
        if in_playlist {
            (
                true,
                rsx! { ListMinus {} },
                t.t("overlay.music.removeFromPlaylist"),
            )
        } else {
            (
                false,
                rsx! { ListPlus {} },
                t.t("overlay.music.addToPlaylist"),
            )
        }
    });
    rsx! {
        div { class: "ov-track", role: "listitem",
            MenuItem {
                class: "ov-track__main",
                focus_key: format!("overlay:track:{}", track.path),
                label: track.title.clone(),
                trailing,
                selected: playing,
                on_press: on_play,
            }
            if let Some((in_playlist, icon, label)) = playlist_button {
                IconButton {
                    focus_key: format!("overlay:track:{}:playlist", track.path),
                    size: IconButtonSize::Sm,
                    variant: IconButtonVariant::Ghost,
                    icon,
                    aria_label: label,
                    active: Some(in_playlist),
                    on_press: move |_: ()| on_playlist.call(!in_playlist),
                }
            }
        }
    }
}
