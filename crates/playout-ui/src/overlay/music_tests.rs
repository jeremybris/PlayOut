use std::collections::HashMap;

use playout_shared::overlay::MusicTrack;
use playout_shared::types::MusicSettingsGameStart;

use super::music::{
    add_to_playlist, audio_volume, game_start_action, next_index, previous_index,
    remove_from_playlist, title_from_path, track_for, track_url, GameStartAction,
};

fn list(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

/// The random number of a call that does not shuffle.
fn unused() -> f64 {
    0.0
}

#[test]
fn encodes_the_whole_relative_path_into_the_track_url() {
    assert_eq!(
        track_url("Artist/Album/01 Song #1.mp3"),
        "playout-music://track/Artist%2FAlbum%2F01%20Song%20%231.mp3"
    );
}

#[test]
fn makes_a_track_from_a_path_the_library_does_not_have() {
    assert_eq!(title_from_path("Artist/Album/01 Song.flac"), "01 Song");
    assert_eq!(
        track_for("Artist/Album/01 Song.flac", &HashMap::new()),
        MusicTrack {
            path: "Artist/Album/01 Song.flac".into(),
            title: "01 Song".into(),
            folder: "Album".into(),
        }
    );
    let known = MusicTrack {
        path: "a.mp3".into(),
        title: "Known".into(),
        folder: String::new(),
    };
    assert_eq!(
        track_for(
            "a.mp3",
            &HashMap::from([("a.mp3".to_string(), known.clone())])
        ),
        known
    );
}

#[test]
fn steps_through_the_queue_wrapping_round() {
    assert_eq!(next_index(3, 0, false, unused), 1);
    assert_eq!(next_index(3, 2, false, unused), 0);
    assert_eq!(previous_index(3, 0), 2);
    assert_eq!(next_index(0, -1, false, unused), -1);
    assert_eq!(previous_index(0, -1), -1);
    assert_eq!(next_index(1, 0, true, unused), 0);
}

#[test]
fn never_shuffles_onto_the_same_track() {
    for r in [0.0, 0.2, 0.49, 0.5, 0.99] {
        let next = next_index(3, 1, true, || r);
        assert_ne!(next, 1);
        assert!(next >= 0);
        assert!(next < 3);
    }
}

#[test]
fn adds_a_track_to_the_playlist_once_and_removes_it() {
    assert_eq!(add_to_playlist(None, "a"), ["a"]);
    assert_eq!(add_to_playlist(Some(&list(&["a"])), "a"), ["a"]);
    assert_eq!(add_to_playlist(Some(&list(&["a"])), "b"), ["a", "b"]);
    assert_eq!(remove_from_playlist(Some(&list(&["a", "b"])), "a"), ["b"]);
    assert_eq!(remove_from_playlist(None, "a"), Vec::<String>::new());
}

#[test]
fn follows_settings_music_game_start_only_when_the_game_has_a_playlist() {
    let a = list(&["a"]);
    assert_eq!(
        game_start_action(MusicSettingsGameStart::Keep, Some(&a)),
        GameStartAction::None
    );
    assert_eq!(
        game_start_action(MusicSettingsGameStart::Play, Some(&[])),
        GameStartAction::None
    );
    assert_eq!(
        game_start_action(MusicSettingsGameStart::Play, None),
        GameStartAction::None
    );
    assert_eq!(
        game_start_action(MusicSettingsGameStart::Play, Some(&a)),
        GameStartAction::Play
    );
    assert_eq!(
        game_start_action(MusicSettingsGameStart::Load, Some(&a)),
        GameStartAction::Load
    );
}

#[test]
fn clamps_the_volume() {
    assert_eq!(audio_volume(2.0), 1.0);
    assert_eq!(audio_volume(-1.0), 0.0);
    assert_eq!(audio_volume(f64::NAN), 0.6);
}
