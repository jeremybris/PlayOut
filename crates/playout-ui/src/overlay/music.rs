//! Pure helpers of the overlay's local music player: track URLs, titles, the queue's next / previous track and
//! the per-game playlist (docs/home-overlay.md "Local music"). The player itself is music_player.rs.

use std::collections::HashMap;

use playout_shared::overlay::MusicTrack;
use playout_shared::types::MusicSettingsGameStart;

/// JS `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` as percent-encoded UTF-8.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The URL the core serves a track at (`playout-music://track/<relative path>`).
pub fn track_url(path: &str) -> String {
    format!("playout-music://track/{}", encode_uri_component(path))
}

/// A title for a path that is not (or not yet) in the library: the file name without its extension.
pub fn title_from_path(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let title = match name.rfind('.') {
        // The extension is a dot and at least one more character ("name." keeps its dot).
        Some(dot) if dot + 1 < name.len() => &name[..dot],
        _ => name,
    };
    if title.is_empty() { name } else { title }.to_string()
}

/// The track for a playlist path: the library's when it has it, else one made from the path.
pub fn track_for(path: &str, by_path: &HashMap<String, MusicTrack>) -> MusicTrack {
    if let Some(known) = by_path.get(path) {
        return known.clone();
    }
    let parts: Vec<&str> = path.split('/').collect();
    MusicTrack {
        path: path.to_string(),
        title: title_from_path(path),
        folder: if parts.len() > 1 {
            parts[parts.len() - 2].to_string()
        } else {
            String::new()
        },
    }
}

/// The queue index after `index`: the next one (wrapping round), or with shuffle a random other one. `random`
/// returns 0 <= n < 1 (`rand::random` in the app, fixed in tests). -1 when the queue is empty.
pub fn next_index(length: usize, index: i64, shuffle: bool, random: impl FnOnce() -> f64) -> i64 {
    if length == 0 {
        return -1;
    }
    if length == 1 {
        return 0;
    }
    let length = length as i64;
    if shuffle {
        // Never the same track twice in a row: pick among the others.
        let pick = (random() * (length - 1) as f64).floor() as i64;
        return if pick >= index { pick + 1 } else { pick };
    }
    (index + 1) % length
}

/// The queue index before `index`, wrapping round; -1 when the queue is empty.
pub fn previous_index(length: usize, index: i64) -> i64 {
    if length == 0 {
        return -1;
    }
    let length = length as i64;
    (index - 1 + length) % length
}

/// The playlist with `path` added at the end (unchanged when it is already there).
pub fn add_to_playlist(list: Option<&[String]>, path: &str) -> Vec<String> {
    let mut current = list.unwrap_or_default().to_vec();
    if !current.iter().any(|p| p == path) {
        current.push(path.to_string());
    }
    current
}

pub fn remove_from_playlist(list: Option<&[String]>, path: &str) -> Vec<String> {
    list.unwrap_or_default()
        .iter()
        .filter(|p| *p != path)
        .cloned()
        .collect()
}

/// What the player does when a game starts (see [`game_start_action`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameStartAction {
    None,
    Play,
    Load,
}

/// What the player does when a game starts: nothing, or play / load (paused) the game's playlist.
pub fn game_start_action(
    game_start: MusicSettingsGameStart,
    playlist: Option<&[String]>,
) -> GameStartAction {
    if playlist.is_none_or(<[String]>::is_empty) {
        return GameStartAction::None;
    }
    match game_start {
        MusicSettingsGameStart::Keep => GameStartAction::None,
        MusicSettingsGameStart::Play => GameStartAction::Play,
        MusicSettingsGameStart::Load => GameStartAction::Load,
    }
}

/// Volume for `<audio>`: 0-1, clamped (a bad saved value must not throw on assignment).
pub fn audio_volume(volume: f64) -> f64 {
    if !volume.is_finite() {
        return 0.6;
    }
    volume.clamp(0.0, 1.0)
}
