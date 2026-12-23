// Port of src/main/convert/converter-tool.test.ts.

use serde_json::json;

use super::converter_tool::{
    converter_entry_path, installed_converter, ConverterInstall, CONVERTER_EXE,
};

fn temp_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-gfc-tool-")
        .tempdir()
        .expect("a temporary folder")
}

// --- the converter download ---

#[test]
fn drops_the_release_zips_top_folder_whichever_slashes_it_uses() {
    assert_eq!(
        converter_entry_path(&["Game Format Converter", "chdman.exe"].join("\\")).as_deref(),
        Some("chdman.exe")
    );
    assert_eq!(
        converter_entry_path("Game Format Converter/sub/x.txt").as_deref(),
        Some("sub/x.txt")
    );
    assert_eq!(
        converter_entry_path("README.md").as_deref(),
        Some("README.md")
    );
}

#[tokio::test]
async fn counts_as_installed_only_with_its_marker_and_its_program_in_place() {
    let tmp = temp_root();
    let root = tmp.path();
    assert_eq!(installed_converter(root).await, None);
    tokio::fs::create_dir(root.join("2.1.0")).await.unwrap();
    tokio::fs::write(
        root.join("playout-converter.json"),
        json!({ "version": "2.1.0", "dir": "2.1.0" }).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(installed_converter(root).await, None);
    tokio::fs::write(root.join("2.1.0").join(CONVERTER_EXE), "")
        .await
        .unwrap();
    assert_eq!(
        installed_converter(root).await,
        Some(ConverterInstall {
            version: "2.1.0".to_string(),
            exe: root.join("2.1.0").join(CONVERTER_EXE),
        })
    );
}
