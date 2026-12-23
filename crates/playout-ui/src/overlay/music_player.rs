//! The overlay's local music player (docs/home-overlay.md "Local music"): the port of overlay/musicPlayer.ts. The
//! queue lives here and the `<audio>` element in music_audio.rs follows it, so music keeps playing while the overlay
//! window is hidden (its page stays alive) and while the user switches tabs.

use std::collections::HashMap;

use playout_shared::overlay::MusicTrack;
use playout_shared::types::MusicSettingsGameStart;

use super::music::{game_start_action, next_index, previous_index, GameStartAction};
use crate::api::client::api;
use crate::lib::log::{create_log, Log};
use crate::state::settings::current_settings;
use crate::store::{create, Shared, StoreApi};

const LOG: Log = create_log("overlay-music");

#[derive(Debug, Clone, PartialEq)]
pub struct MusicPlayerState {
    pub folder: Option<String>,
    pub tracks: Shared<Vec<MusicTrack>>,
    pub by_path: Shared<HashMap<String, MusicTrack>>,
    pub loaded: bool,
    pub loading: bool,
    /// Paths relative to the music folder.
    pub queue: Shared<Vec<String>>,
    /// The current track's index in `queue`; -1 = nothing loaded.
    pub index: i64,
    pub playing: bool,
    pub shuffle: bool,
}

/// `useMusicPlayer`.
pub static MUSIC_PLAYER: StoreApi<MusicPlayerState> = create(|| MusicPlayerState {
    folder: None,
    tracks: Shared::default(),
    by_path: Shared::default(),
    loaded: false,
    loading: false,
    queue: Shared::default(),
    index: -1,
    playing: false,
    shuffle: false,
});

/// `useMusicPlayer(selector)`.
pub fn use_music_player<S: PartialEq + 'static>(
    selector: impl Fn(&MusicPlayerState) -> S + 'static,
) -> S {
    MUSIC_PLAYER.use_select(selector)
}

impl StoreApi<MusicPlayerState> {
    pub async fn load_library(&'static self) {
        if self.with(|s| s.loading) {
            return;
        }
        self.set_state(|s| s.loading = true);
        match api().get_music_library().await {
            Ok(library) => self.set_state(|s| {
                s.by_path = Shared::new(
                    library
                        .tracks
                        .iter()
                        .map(|t| (t.path.clone(), t.clone()))
                        .collect(),
                );
                s.folder = library.folder;
                s.tracks = Shared::new(library.tracks);
                s.loaded = true;
                s.loading = false;
            }),
            Err(err) => {
                LOG.error(format_args!("getMusicLibrary failed: {err}"));
                self.set_state(|s| {
                    s.loaded = true;
                    s.loading = false;
                });
            }
        }
    }

    /// Replace the queue and start at `start` (playing, or paused when `autoplay` is false).
    // PORT-NOTE: the original's defaults (`start = 0, autoplay = true`) are written at the call sites.
    pub fn play_queue(&'static self, paths: Vec<String>, start: usize, autoplay: bool) {
        if paths.is_empty() {
            return;
        }
        let index = start.min(paths.len() - 1) as i64;
        self.set_state(|s| {
            s.queue = Shared::new(paths);
            s.index = index;
            s.playing = autoplay;
        });
    }

    pub fn toggle(&'static self) {
        let state = self.get_state();
        // Nothing loaded yet: Play starts the whole folder.
        if state.index < 0 || state.queue.is_empty() {
            self.play_queue(
                state.tracks.iter().map(|t| t.path.clone()).collect(),
                0,
                true,
            );
            return;
        }
        self.set_state(|s| s.playing = !s.playing);
    }

    pub fn set_playing(&'static self, playing: bool) {
        self.set_state(|s| s.playing = playing);
    }

    pub fn next(&'static self) {
        let next = self.with(|s| next_index(s.queue.len(), s.index, s.shuffle, rand::random));
        if next >= 0 {
            self.set_state(|s| s.index = next);
        }
    }

    pub fn previous(&'static self) {
        let previous = self.with(|s| previous_index(s.queue.len(), s.index));
        if previous >= 0 {
            self.set_state(|s| s.index = previous);
        }
    }

    pub fn set_shuffle(&'static self, shuffle: bool) {
        self.set_state(|s| s.shuffle = shuffle);
    }
}

/// The path of the track the player is on, or None.
pub fn current_path(state: &MusicPlayerState) -> Option<String> {
    let index = usize::try_from(state.index).ok()?;
    state.queue.get(index).cloned()
}

/// 'session:started': play or load the game's playlist when settings.music.gameStart asks for it. The game is read
/// from the API (the overlay's copy may predate a playlist edited in PlayOut's window).
pub async fn on_game_started(game_id: String) {
    let settings = current_settings();
    let game_start = settings.music.game_start;
    // Without a music folder the playlist's paths cannot be served: nothing to play (and no error toast).
    if game_start == MusicSettingsGameStart::Keep
        || settings.music.folder.as_deref().is_none_or(str::is_empty)
    {
        return;
    }
    let game = match api().get_game(&game_id).await {
        Ok(game) => game,
        Err(err) => {
            LOG.error(format_args!("game start music for {game_id} failed: {err}"));
            return;
        }
    };
    let playlist = game.and_then(|game| game.user.playlist);
    let action = game_start_action(game_start, playlist.as_deref());
    let Some(playlist) = playlist.filter(|_| action != GameStartAction::None) else {
        return;
    };
    if !MUSIC_PLAYER.with(|s| s.loaded) {
        MUSIC_PLAYER.load_library().await;
    }
    MUSIC_PLAYER.play_queue(playlist, 0, action == GameStartAction::Play);
}
