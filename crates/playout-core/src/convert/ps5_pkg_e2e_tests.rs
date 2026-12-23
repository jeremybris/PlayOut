// The real thing: Settings › Convert › PlayStation 5 › PKG → Game Folder through the built PS5 package helper
// (resources\ps5pkg\PlayOutPs5Pkg.exe) on a fake package. Skipped unless PLAYOUT_PS5_PKG names a fake (FPKG) PS5
// package; PLAYOUT_PS5_EXPECT may name a file the result must hold (relative, e.g. `eboot.bin`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;

use playout_shared::convert::{ConvertItemState, ConvertRequest};

use super::convert_service::ConvertEnsure;
use super::convert_service_tests::{read_dir_sorted, Harness, Options};

fn helper_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("ps5pkg")
        .join("PlayOutPs5Pkg.exe")
}

// --- PS5 package to game folder with the real helper ---

#[tokio::test]
async fn unpacks_a_fake_package_next_to_it_and_keeps_the_package() {
    let Some(source) = std::env::var_os("PLAYOUT_PS5_PKG").filter(|v| !v.is_empty()) else {
        return;
    };
    let tmp = tempfile::Builder::new()
        .prefix("playout-ps5-e2e-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    let pkg = dir.join("Test Game.pkg");
    std::fs::copy(&source, &pkg).unwrap();
    let ensure: ConvertEnsure = Arc::new(|| {
        async { Err(anyhow::anyhow!("no converter for a built-in direction")) }.boxed()
    });
    let t = Harness::new(
        dir,
        Options {
            rom_extensions: Some(Arc::new(|_: &str| Some(vec![".pkg".to_string()]))),
            ensure: Some(ensure),
            ps5_helper: Some(helper_path()),
            ..Options::default()
        },
    );
    t.service
        .start(ConvertRequest {
            platform_id: "ps5".to_string(),
            pair_id: "ps5-pkg-folder".to_string(),
            reversed: false,
            paths: vec![pkg.to_string_lossy().into_owned()],
        })
        .await
        .unwrap();
    let status = t.finished_within(Duration::from_secs(10 * 60)).await;
    let item = status.items[0].clone();
    assert_eq!(item.state, ConvertItemState::Done, "{:?}", item.detail);
    let out = dir.join("Test Game");
    assert_eq!(item.output, Some(out.to_string_lossy().into_owned()));
    assert!(
        std::fs::read_to_string(out.join("sce_sys").join("param.json"))
            .unwrap()
            .contains("contentId")
    );
    if let Some(expect) = std::env::var_os("PLAYOUT_PS5_EXPECT").filter(|v| !v.is_empty()) {
        assert!(out.join(expect).exists());
    }
    assert!(pkg.exists());
    assert!(t.trashed.lock().is_empty());
    assert_eq!(
        read_dir_sorted(dir)
            .into_iter()
            .filter(|n| n.contains(".extracting."))
            .collect::<Vec<_>>(),
        Vec::<String>::new()
    );
}
