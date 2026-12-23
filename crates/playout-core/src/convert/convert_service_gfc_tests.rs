// Port of src/main/convert/convert-service.gfc.test.ts.
//
// Against the real Game Format Converter (opt-in: PLAYOUT_GFC_EXE = its "Game Format Converter.exe"), on made-up
// discs in a temporary folder: PlayOut's runner, its verdict and output reading, the two-step route, and recycling.
//
// PORT-NOTE: `describe.skipIf(!EXE)`: without PLAYOUT_GFC_EXE each test returns at once. The original's tests shared
// one temporary folder; each has its own here (their file names never met).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use playout_shared::convert::{ConvertItemState, ConvertStatus};

use super::convert_service::ConvertEnsure;
use super::convert_service_tests::{join, request, text, Harness, Options};
use super::converter_tool::ConverterInstall;

fn exe() -> Option<String> {
    std::env::var("PLAYOUT_GFC_EXE")
        .ok()
        .filter(|exe| !exe.is_empty())
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-gfc-")
        .tempdir()
        .expect("a temporary folder")
}

struct Converted {
    status: ConvertStatus,
    trashed: Vec<String>,
}

async fn convert(
    dir: &Path,
    exe: &str,
    platform_id: &str,
    pair_id: &str,
    reversed: bool,
    paths: &[&str],
) -> Converted {
    let exe = PathBuf::from(exe);
    let ensure: ConvertEnsure = Arc::new(move || {
        let exe = exe.clone();
        async move {
            anyhow::Ok(ConverterInstall {
                version: "test".to_string(),
                exe,
            })
        }
        .boxed()
    });
    let t = Harness::new(
        dir,
        Options {
            ensure: Some(ensure),
            trash_removes: true,
            // The real converter: PlayOut's own runner.
            real_run: true,
            ..Options::default()
        },
    );
    t.service
        .start(request(platform_id, pair_id, reversed, paths))
        .await
        .expect("a started run");
    let status = t.finished_within(Duration::from_secs(120)).await;
    let trashed = t.trashed.lock().clone();
    Converted { status, trashed }
}

#[tokio::test]
async fn iso_to_chd_to_iso_gives_the_same_disc_back() {
    let Some(exe) = exe() else { return };
    let tmp = temp_dir();
    let dir = tmp.path();
    let data = vec![7_u8; 2048 * 600];
    let iso = join(dir, &["Disc.iso"]);
    tokio::fs::write(&iso, &data).await.unwrap();
    let there = convert(dir, &exe, "ps2", "ps2-iso-chd", false, &[&iso]).await;
    assert_eq!(there.status.items[0].state, ConvertItemState::Done);
    assert_eq!(there.status.items[0].output, Some(join(dir, &["Disc.chd"])));
    assert_eq!(there.trashed, vec![iso.clone()]);
    let back = convert(
        dir,
        &exe,
        "ps2",
        "ps2-iso-chd",
        true,
        &[&join(dir, &["Disc.chd"])],
    )
    .await;
    assert_eq!(back.status.items[0].state, ConvertItemState::Done);
    assert_eq!(back.status.items[0].output, Some(iso.clone()));
    assert_eq!(tokio::fs::read(&iso).await.unwrap(), data);
}

#[tokio::test]
async fn iso_to_cue_bin_goes_through_a_chd_and_back_to_an_iso() {
    let Some(exe) = exe() else { return };
    let tmp = temp_dir();
    let dir = tmp.path();
    let data = vec![9_u8; 2048 * 600];
    let iso = join(dir, &["Bin Game.iso"]);
    tokio::fs::write(&iso, &data).await.unwrap();
    let there = convert(dir, &exe, "ps2", "ps2-iso-bin", false, &[&iso]).await;
    assert_eq!(there.status.items[0].state, ConvertItemState::Done);
    assert_eq!(
        there.status.items[0].output,
        Some(join(dir, &["Bin Game.cue"]))
    );
    let cue = join(dir, &["Bin Game.cue"]);
    let back = convert(dir, &exe, "ps2", "ps2-iso-bin", true, &[&cue]).await;
    assert_eq!(back.status.items[0].state, ConvertItemState::Done);
    assert_eq!(back.status.items[0].output, Some(iso.clone()));
    let mut trashed = back.trashed.clone();
    trashed.sort();
    let mut expected = vec![join(dir, &["Bin Game.bin"]), cue];
    expected.sort();
    assert_eq!(trashed, expected);
    assert_eq!(tokio::fs::read(&iso).await.unwrap(), data);
}

#[tokio::test]
async fn iso_to_cso_and_zso_and_back() {
    let Some(exe) = exe() else { return };
    let tmp = temp_dir();
    let dir = tmp.path();
    let data = vec![3_u8; 2048 * 600];
    for (pair_id, ext) in [("psp-iso-cso", ".cso"), ("psp-iso-zso", ".zso")] {
        let iso = join(dir, &[&format!("Psp{ext}.iso").replacen(ext, "", 1)]);
        tokio::fs::write(&iso, &data).await.unwrap();
        let there = convert(dir, &exe, "psp", pair_id, false, &[&iso]).await;
        assert_eq!(there.status.items[0].state, ConvertItemState::Done);
        let made = there.status.items[0].output.clone().expect("a result");
        assert!(made.ends_with(ext), "{made}");
        let back = convert(dir, &exe, "psp", pair_id, true, &[&made]).await;
        assert_eq!(back.status.items[0].state, ConvertItemState::Done);
        assert_eq!(back.status.items[0].output, Some(iso.clone()));
        assert_eq!(tokio::fs::read(&iso).await.unwrap(), data);
    }
}

#[tokio::test]
async fn a_cd_with_an_audio_track_goes_to_chd_and_back_to_cue_bin_one_bin() {
    let Some(exe) = exe() else { return };
    let tmp = temp_dir();
    let dir = tmp.path();
    let data = vec![5_u8; 2352 * 300];
    let audio = vec![0x21_u8; 2352 * 300];
    tokio::fs::write(dir.join("Two Track (Track 1).bin"), &data)
        .await
        .unwrap();
    tokio::fs::write(dir.join("Two Track (Track 2).bin"), &audio)
        .await
        .unwrap();
    let cue = join(dir, &["Two Track.cue"]);
    tokio::fs::write(
        &cue,
        [
            "FILE \"Two Track (Track 1).bin\" BINARY",
            "  TRACK 01 MODE2/2352",
            "    INDEX 01 00:00:00",
            "FILE \"Two Track (Track 2).bin\" BINARY",
            "  TRACK 02 AUDIO",
            "    INDEX 00 00:00:00",
            "    INDEX 01 00:02:00",
            "",
        ]
        .join("\r\n"),
    )
    .await
    .unwrap();
    let there = convert(dir, &exe, "psx", "psx-cue-chd", false, &[&cue]).await;
    assert_eq!(there.status.items[0].state, ConvertItemState::Done);
    assert_eq!(
        there.status.items[0].output,
        Some(join(dir, &["Two Track.chd"]))
    );
    assert_eq!(there.trashed.len(), 3);
    let back = convert(
        dir,
        &exe,
        "psx",
        "psx-cue-chd",
        true,
        &[&join(dir, &["Two Track.chd"])],
    )
    .await;
    assert_eq!(back.status.items[0].state, ConvertItemState::Done);
    assert!(back.status.items[0]
        .output
        .as_deref()
        .is_some_and(|output| output.to_lowercase().ends_with(".cue")));
}

#[tokio::test]
async fn reports_the_converters_refusal_and_keeps_the_file() {
    let Some(exe) = exe() else { return };
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = join(dir, &["NotXbox.iso"]);
    tokio::fs::write(&iso, vec![1_u8; 2048 * 600])
        .await
        .unwrap();
    let result = convert(dir, &exe, "xbox360", "x360-iso-zar", false, &[&iso]).await;
    assert_eq!(result.status.items[0].state, ConvertItemState::Failed);
    assert!(result.status.items[0]
        .detail
        .as_deref()
        .is_some_and(|detail| !detail.is_empty()));
    assert!(result.trashed.is_empty());
    assert!(tokio::fs::metadata(&iso).await.is_ok(), "{}", text(&iso));
}
