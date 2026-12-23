use std::path::{Path, PathBuf};
use std::sync::Arc;

use playout_shared::overlay::MusicTrack;

use super::music_library::{
    clear_music_cache, compare_tracks, list_music, music_extension, scan_music, track_for,
    ScanMusicOptions, CACHE_MS,
};

/// `fs.symlinkSync(target, link, 'junction')`: a junction on Windows (no privilege needed), a symlink elsewhere.
pub(super) fn make_junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
}

// PORT-NOTE: the TS tests shared one folder made in `beforeAll`; Rust tests run side by side, so each makes its own
// (the cache test adds a file to it).
struct Fixture {
    _base: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn touch(&self, rel: &str) {
        let file = self.root.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "x").unwrap();
    }
}

fn fixture() -> Fixture {
    let base = tempfile::Builder::new()
        .prefix("playout-music-")
        .tempdir()
        .unwrap();
    let root = base.path().join("Music");
    let outside = base.path().join("Elsewhere");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.mp3"), "x").unwrap();
    let fixture = Fixture { _base: base, root };
    fixture.touch("Root Song.MP3");
    fixture.touch("Artist B/10 Ten.flac");
    fixture.touch("Artist B/2 Two.ogg");
    fixture.touch("Artist A/Album/a.b.c.opus");
    fixture.touch("Artist A/cover.jpg");
    fixture.touch("Artist A/notes.txt");
    fixture.touch("1/2/3/4/5/6/deep6.wav");
    fixture.touch("1/2/3/4/5/6/7/deep7.wav");
    for ext in ["m4a", "aac", "mp3"] {
        fixture.touch(&format!("Formats/f.{ext}"));
    }
    // A junction out of the folder (no admin needed, unlike a symlink): never followed.
    make_junction(&outside, &fixture.root.join("Link"));
    fixture
}

fn track(path: &str, title: &str, folder: &str) -> MusicTrack {
    MusicTrack {
        path: path.to_string(),
        title: title.to_string(),
        folder: folder.to_string(),
    }
}

#[test]
fn knows_the_formats() {
    assert_eq!(music_extension("a.FLAC"), Some("flac"));
    assert_eq!(music_extension("a.opus"), Some("opus"));
    assert_eq!(music_extension("a.jpg"), None);
    assert_eq!(music_extension("mp3"), None);
}

#[test]
fn names_a_track_from_its_file_and_parent_folder() {
    assert_eq!(
        track_for("x/y/Song.name.mp3", "Music"),
        track("x/y/Song.name.mp3", "Song.name", "y")
    );
    assert_eq!(track_for("Song.mp3", "Music").folder, "Music");
}

#[tokio::test]
async fn lists_audio_files_sorted_by_folder_then_title_to_depth_6_skipping_links() {
    let fx = fixture();
    let tracks = scan_music(&fx.root, ScanMusicOptions::default()).await;
    // Folders '6' < 'Album' < 'Artist B' < 'Formats' < 'Music' (the root's own files); numbers sort naturally.
    assert_eq!(
        tracks.iter().map(|t| t.path.as_str()).collect::<Vec<_>>(),
        vec![
            "1/2/3/4/5/6/deep6.wav",
            "Artist A/Album/a.b.c.opus",
            "Artist B/2 Two.ogg",
            "Artist B/10 Ten.flac",
            "Formats/f.aac",
            "Formats/f.m4a",
            "Formats/f.mp3",
            "Root Song.MP3",
        ]
    );
    assert_eq!(tracks[0], track("1/2/3/4/5/6/deep6.wav", "deep6", "6"));
    assert_eq!(tracks[7], track("Root Song.MP3", "Root Song", "Music"));
}

#[tokio::test]
async fn stops_at_the_track_cap() {
    let fx = fixture();
    let tracks = scan_music(
        &fx.root,
        ScanMusicOptions {
            max_tracks: Some(3),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(tracks.len(), 3);
}

#[tokio::test]
async fn gives_no_tracks_for_a_missing_folder() {
    let fx = fixture();
    assert_eq!(
        scan_music(fx.root.join("nope"), ScanMusicOptions::default()).await,
        Vec::<MusicTrack>::new()
    );
}

#[tokio::test]
async fn caches_per_folder_for_a_minute() {
    let fx = fixture();
    let root = fx.root.to_string_lossy().into_owned();
    // PORT-NOTE: the TS cleared the whole cache here and when the file was done; other tests of this crate may be
    // using the cache at the same moment, so only this test's folder is cleared.
    clear_music_cache(Some(&root));
    let t0: i64 = 1_000_000;
    let first = list_music(&root, Some(t0)).await;
    fx.touch("New.mp3");
    // Windows paths are one entry whatever their case.
    let same = if cfg!(windows) {
        root.to_uppercase()
    } else {
        root.clone()
    };
    assert!(Arc::ptr_eq(
        &list_music(&same, Some(t0 + 1000)).await,
        &first
    ));
    let later = list_music(&root, Some(t0 + CACHE_MS + 1)).await;
    assert!(!Arc::ptr_eq(&later, &first));
    assert!(later.iter().any(|t| t.path == "New.mp3"));
    clear_music_cache(Some(&root));
    assert!(!Arc::ptr_eq(
        &list_music(&root, Some(t0 + CACHE_MS + 2)).await,
        &later
    ));
    clear_music_cache(Some(&root));
}

// Not in the TS tests: `Intl.Collator` itself is what they relied on. The order is what Node gives.
#[test]
fn sorts_titles_as_intl_collator_does() {
    let mut titles = vec![
        "Rz",
        "Røyksopp",
        "Ro",
        "Af",
        "Æon",
        "a-b",
        "a_b",
        "a b",
        "ab",
        "10",
        "2",
        "(x",
        "!x",
        "…And",
    ];
    titles.sort_by(|a, b| compare_tracks(&track("", a, "f"), &track("", b, "f")));
    assert_eq!(
        titles,
        vec![
            "!x",
            "…And",
            "(x",
            "2",
            "10",
            "a b",
            "a_b",
            "a-b",
            "ab",
            "Æon",
            "Af",
            "Ro",
            "Røyksopp",
            "Rz",
        ]
    );
    // Equal but for case, accents and leading zeros: the path decides.
    for (a, b) in [
        ("Royksopp", "RØYKSOPP"),
        ("strasse", "Straße"),
        ("7", "007"),
    ] {
        assert!(compare_tracks(&track("1", a, "f"), &track("2", b, "f")).is_lt());
        assert!(compare_tracks(&track("2", a, "f"), &track("1", b, "f")).is_gt());
    }
}

// Not in the TS tests: a promise runs by itself, a Rust future does not.
#[tokio::test]
async fn starts_the_scan_without_being_awaited() {
    let fx = fixture();
    let root = fx.root.to_string_lossy().into_owned();
    let mut done = false;
    // Each scan is polled once only, after a pause: one that had not started by itself is never ready then. The
    // pause grows, for a busy machine.
    for attempt in 1..=20 {
        clear_music_cache(Some(&root));
        let scan = list_music(&root, Some(1_000_000));
        tokio::time::sleep(std::time::Duration::from_millis(50 * attempt)).await;
        if futures::FutureExt::now_or_never(scan).is_some() {
            done = true;
            break;
        }
    }
    clear_music_cache(Some(&root));
    assert!(done, "the scan never ran by itself");
}
