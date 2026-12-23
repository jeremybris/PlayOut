use std::path::{Path, PathBuf};

use super::sources::{cue_files, gdi_files, m3u_files, source_files};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-sources-")
        .tempdir()
        .unwrap()
}

fn touch(dir: &Path, name: &str) {
    touch_with(dir, name, "x");
}

fn touch_with(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).unwrap();
}

/// `p.slice(dir.length + 1)`: the path below `dir`.
fn below(dir: &Path, path: &Path) -> String {
    let dir = dir.to_string_lossy();
    path.to_string_lossy()[dir.len() + 1..].to_string()
}

// --- game image sources ---

#[test]
fn reads_the_files_of_a_cue_sheet_a_gdi_and_a_playlist() {
    let d = Path::new("D:");
    assert_eq!(
        cue_files(
            "FILE \"Game (Track 1).bin\" BINARY\r\n  TRACK 01 MODE2/2352\nFILE track2.bin BINARY",
            d
        ),
        vec![d.join("Game (Track 1).bin"), d.join("track2.bin")]
    );
    assert_eq!(
        gdi_files(
            "3\n1 0 4 2352 track01.bin 0\n2 600 0 2352 \"track 02.raw\" 0\n",
            d
        ),
        vec![d.join("track01.bin"), d.join("track 02.raw")]
    );
    assert_eq!(
        m3u_files("# discs\nDisc 1.chd\n\nDisc 2.chd\n", d),
        vec![d.join("Disc 1.chd"), d.join("Disc 2.chd")]
    );
}

#[tokio::test]
async fn gives_a_cue_with_its_bins_leaving_out_what_is_not_there() {
    let tmp = temp();
    let dir = tmp.path();
    touch_with(
        dir,
        "Game.cue",
        "FILE \"Game (Track 1).bin\" BINARY\nFILE \"Game (Track 2).bin\" BINARY\nFILE \"Gone.bin\" BINARY",
    );
    touch(dir, "Game (Track 1).bin");
    touch(dir, "Game (Track 2).bin");
    assert_eq!(
        source_files(dir.join("Game.cue")).await.unwrap(),
        vec![
            dir.join("Game.cue"),
            dir.join("Game (Track 1).bin"),
            dir.join("Game (Track 2).bin"),
        ]
    );
}

#[tokio::test]
async fn gives_a_playlist_with_its_discs_and_their_bins() {
    let tmp = temp();
    let dir = tmp.path();
    touch_with(dir, "Game.m3u", "Game (Disc 1).cue\nGame (Disc 2).chd\n");
    touch_with(dir, "Game (Disc 1).cue", "FILE \"Disc1.bin\" BINARY");
    touch(dir, "Disc1.bin");
    touch(dir, "Game (Disc 2).chd");
    let files: Vec<String> = source_files(dir.join("Game.m3u"))
        .await
        .unwrap()
        .iter()
        .map(|p| below(dir, p))
        .collect();
    assert_eq!(
        files,
        vec![
            "Game.m3u",
            "Game (Disc 1).cue",
            "Game (Disc 2).chd",
            "Disc1.bin"
        ]
    );
}

#[tokio::test]
async fn gives_every_piece_of_a_split_ps3_image_and_a_folder_or_plain_file_alone() {
    let tmp = temp();
    let dir = tmp.path();
    for name in [
        "Game.iso.0",
        "Game.iso.1",
        "Game.iso.2",
        "Other.iso.1",
        "Game.iso",
    ] {
        touch(dir, name);
    }
    let mut pieces: Vec<String> = source_files(dir.join("Game.iso.0"))
        .await
        .unwrap()
        .iter()
        .map(|p| below(dir, p))
        .collect();
    pieces.sort();
    assert_eq!(pieces, vec!["Game.iso.0", "Game.iso.1", "Game.iso.2"]);
    assert_eq!(
        source_files(dir.join("Game.iso")).await.unwrap(),
        vec![dir.join("Game.iso")]
    );
    std::fs::create_dir(dir.join("BLUS00001")).unwrap();
    assert_eq!(
        source_files(dir.join("BLUS00001")).await.unwrap(),
        vec![PathBuf::from(dir.join("BLUS00001"))]
    );
}

/// Not in the original: a drive-relative name stays below the sheet's folder, as Node's `join` keeps it.
#[cfg(windows)]
#[test]
fn a_drive_relative_name_does_not_leave_the_folder() {
    assert_eq!(
        cue_files("FILE \"C:x.bin\" BINARY", Path::new("D:\\Games")),
        vec![PathBuf::from("D:\\Games\\C:x.bin")]
    );
}

/// Not in the original: what counts as white space is JavaScript's set (the byte order mark is, U+0085 is not).
#[test]
fn white_space_in_a_sheet_is_javascripts() {
    let d = Path::new("Games");
    assert_eq!(
        cue_files("\u{feff}FILE a\u{85}b.bin BINARY", d),
        vec![d.join("a\u{85}b.bin")]
    );
    assert_eq!(
        gdi_files("1\n\u{feff}1 0 4 2352 a\u{85}b.bin 0", d),
        vec![d.join("a\u{85}b.bin")]
    );
    assert_eq!(
        m3u_files("\u{feff}a.chd\u{85}\n", d),
        vec![d.join("a.chd\u{85}")]
    );
}
