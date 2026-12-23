// Port of src/main/convert/god.test.ts.

use std::fs;
use std::path::{Path, PathBuf};

use super::convert_service::take_name;
use super::converter_tool::{version_at_least, MIN_CONVERTER_VERSION};
use super::god::{god_games, god_packages_in, locale_compare};

/// A package header: its magic and, at 0x344, its content type.
fn header(magic: &str, content_type: u32) -> Vec<u8> {
    let mut b = vec![0_u8; 0x348];
    b[..magic.len()].copy_from_slice(magic.as_bytes());
    b[0x344..0x348].copy_from_slice(&content_type.to_be_bytes());
    b
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("god-")
        .tempdir()
        .expect("a temporary folder")
}

// --- godPackagesIn ---

#[tokio::test]
async fn finds_each_package_magic_no_extension_its_data_folder_beside_it_from_the_title_folder_down(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let content = dir.join("4D5307E6").join("00007000");
    fs::create_dir_all(content.join("ABCDEF0123.data")).unwrap();
    fs::create_dir_all(content.join("FEDCBA3210.data")).unwrap();
    fs::write(content.join("ABCDEF0123"), header("LIVE", 0x7000)).unwrap();
    fs::write(content.join("FEDCBA3210"), header("CON ", 0x4000)).unwrap();
    // An Original Xbox package (0x5000) with its .data folder is not a disc game for the converter.
    fs::create_dir(content.join("XBOX1PKG.data")).unwrap();
    fs::write(content.join("XBOX1PKG"), header("LIVE", 0x5000)).unwrap();
    // Not packages: no .data folder, another magic, an extension.
    fs::write(content.join("LONELY"), "LIVE").unwrap();
    fs::create_dir(content.join("OTHER.data")).unwrap();
    fs::write(content.join("OTHER"), "XYZW").unwrap();
    assert_eq!(
        god_packages_in(dir, None).await,
        vec![content.join("ABCDEF0123"), content.join("FEDCBA3210")]
    );
}

#[test]
fn tells_one_game_its_discs_under_one_title_id_from_several() {
    assert_eq!(
        god_games(&["C:/c/4D5307E6/00007000/A", "C:/c/4D5307E6/00007000/B"]),
        1
    );
    assert_eq!(
        god_games(&["C:/c/4D5307E6/00007000/A", "C:/c/415607D1/00007000/B"]),
        2
    );
}

#[tokio::test]
async fn finds_nothing_in_a_folder_without_a_package() {
    let tmp = temp_dir();
    let dir = tmp.path();
    fs::write(dir.join("game.iso"), "x").unwrap();
    assert_eq!(god_packages_in(dir, None).await, Vec::<PathBuf>::new());
}

// --- takeName ---

#[tokio::test]
async fn gives_a_same_extension_result_the_originals_name_once_the_original_is_gone_never_over_a_file(
) {
    let tmp = temp_dir();
    let dir: &Path = tmp.path();
    let original = dir.join("Mario.nds");
    let output = dir.join("Mario (trimmed).nds");
    fs::write(&output, "new").unwrap();
    fs::write(&original, "old").unwrap();
    assert_eq!(take_name(&output, &original).await, output);
    fs::remove_file(&original).unwrap();
    assert_eq!(take_name(&output, &original).await, original);
    assert_eq!(
        take_name(dir.join("x.sfc"), dir.join("x.smc")).await,
        dir.join("x.sfc")
    );
}

// --- converter version ---

#[test]
fn needs_2_1_1_or_newer() {
    assert_eq!(MIN_CONVERTER_VERSION, "2.1.1");
    assert!(version_at_least("2.1.1", "2.1.1"));
    assert!(version_at_least("2.10.0", "2.1.1"));
    assert!(!version_at_least("2.1.0", "2.1.1"));
    assert!(!version_at_least("2.1", "2.1.1"));
    assert!(version_at_least("3", "2.1.1"));
}

// --- Rust only: the order `localeCompare` gives ---

#[test]
fn orders_names_as_locale_compare_does() {
    let mut names = vec![
        "B.xex", "a(b)", "a-b", "a b", "a1", "ab", "Ab", "é.xex", "f.xex",
    ];
    names.sort_by(|a, b| locale_compare(a, b));
    // `names.sort((a, b) => a.localeCompare(b))` in Node.
    assert_eq!(
        names,
        vec!["a b", "a-b", "a(b)", "a1", "ab", "Ab", "B.xex", "é.xex", "f.xex"]
    );
}
