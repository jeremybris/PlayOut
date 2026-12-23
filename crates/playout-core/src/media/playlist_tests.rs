use playout_shared::overlay::MusicTrack;

use super::playlist::{
    add_track, dedupe_playlist, move_track, normalize_track_path, playlist_tracks, prune_playlist,
    remove_track, same_playlist, shift_track,
};

fn t(p: &str) -> MusicTrack {
    MusicTrack {
        path: p.to_string(),
        title: p.to_string(),
        folder: String::new(),
    }
}

#[test]
fn normalizes_paths() {
    assert_eq!(normalize_track_path(".\\A\\\\b.mp3"), "A/b.mp3");
    assert_eq!(normalize_track_path("/a/./b.mp3/"), "a/b.mp3");
    assert_eq!(normalize_track_path(""), "");
}

#[test]
fn dedupes_without_case_keeping_the_first() {
    assert_eq!(
        dedupe_playlist(&["A/x.mp3", "a\\X.mp3", "", "b.mp3", "B.MP3"]),
        vec!["A/x.mp3", "b.mp3"]
    );
}

#[test]
fn adds_once_at_the_end_or_at_an_index() {
    assert_eq!(add_track(&["a", "b"], "c", None), vec!["a", "b", "c"]);
    assert_eq!(add_track(&["a", "b"], "B", None), vec!["a", "b"]);
    assert_eq!(add_track(&["a", "b"], "c", Some(0)), vec!["c", "a", "b"]);
    assert_eq!(add_track(&["a", "b"], "c", Some(99)), vec!["a", "b", "c"]);
    assert_eq!(add_track(&["a"], "", None), vec!["a"]);
    let list = vec!["a".to_string()];
    add_track(&list, "b", None);
    assert_eq!(list, vec!["a"]);
}

#[test]
fn removes_without_case() {
    assert_eq!(remove_track(&["a/x", "b", "A/X"], "a\\x"), vec!["b"]);
    assert_eq!(remove_track(&["a"], "z"), vec!["a"]);
}

#[test]
fn moves_to_a_position_or_by_a_step_clamped() {
    assert_eq!(move_track(&["a", "b", "c"], "a", 2), vec!["b", "c", "a"]);
    assert_eq!(move_track(&["a", "b", "c"], "c", 0), vec!["c", "a", "b"]);
    assert_eq!(move_track(&["a", "b", "c"], "b", -5), vec!["b", "a", "c"]);
    assert_eq!(move_track(&["a", "b", "c"], "z", 0), vec!["a", "b", "c"]);
    assert_eq!(shift_track(&["a", "b", "c"], "b", -1), vec!["b", "a", "c"]);
    assert_eq!(shift_track(&["a", "b", "c"], "b", 1), vec!["a", "c", "b"]);
    assert_eq!(shift_track(&["a", "b", "c"], "c", 1), vec!["a", "b", "c"]);
}

#[test]
fn drops_paths_the_library_lost_taking_its_spelling() {
    let lib = vec![t("Artist/Song.mp3"), t("b.mp3")];
    assert_eq!(
        prune_playlist(&["artist/song.mp3", "gone.mp3", "b.mp3"], &lib),
        vec!["Artist/Song.mp3", "b.mp3"]
    );
    assert_eq!(
        playlist_tracks(&["b.mp3", "gone.mp3", "ARTIST/song.mp3"], &lib),
        vec![lib[1].clone(), lib[0].clone()]
    );
}

#[test]
fn compares_playlists() {
    assert!(same_playlist(&["a", "b"], &["a", "b"]));
    assert!(!same_playlist(&["a", "b"], &["b", "a"]));
    assert!(!same_playlist(&["a"], &["a", "b"]));
}
