// Port of src/main/installs/progress.test.ts.
// Progress readers against fixture files: a Steam manifest mid-download, GOG and EA log lines, an Epic .item with a
// growing folder, a Battle.net product.db encoded from the schema, an Xbox folder and a Ubisoft registry key.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::InstallState;
use prost::Message;
use serde_json::json;

use super::battlenet_progress::{
    create_battlenet_probe, progress_from_product_db, wire, ActiveInstallView, ActiveOperation,
    BaseProductStateView, BattlenetProbeDeps, CachedProductStateView, ProductDbView,
    ProductInstallView, ProductOperationsView, UpdateProgressView,
};
use super::ea_progress::{
    apply_ea_log_line, create_ea_probe, empty_ea_state, progress_from_ea_state, EaInstallIds,
    EaProbeDeps,
};
use super::epic_progress::{
    create_epic_probe, progress_from_item, EpicItemManifest, EpicProbeDeps,
};
use super::gog_progress::{
    apply_galaxy_log_line, create_gog_probe, empty_galaxy_state, progress_from_galaxy_state,
    GogProbeDeps,
};
use super::log_tail::{create_log_tail, CreateLogTailOptions};
use super::steam_progress::{
    create_steam_probe, parse_acf_progress, progress_from_acf, AcfProgress, SteamProbeDeps,
};
use super::tracker::ProbeResult;
use super::ubisoft_progress::{
    create_ubisoft_probe, progress_from_state, ReadRegistryKeyFn, UbisoftProbeDeps,
};
use super::xbox_progress::{create_xbox_probe, folder_key, XboxProbeDeps};
use crate::system::registry::{ReadRegistryKeyOptions, RegistryHive, RegistryKey};

fn acf(fields: &[(&str, &str)]) -> String {
    let lines: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("\t\"{k}\"\t\t\"{v}\""))
        .collect();
    format!("\"AppState\"\n{{\n{}\n}}\n", lines.join("\n"))
}

fn mid_download() -> String {
    acf(&[
        ("appid", "35140"),
        ("name", "Batman: Arkham Asylum GOTY Edition"),
        ("StateFlags", "1026"),
        ("installdir", "Batman Arkham Asylum GOTY"),
        ("buildid", "0"),
        ("TargetBuildID", "1234"),
        ("BytesToDownload", "7789490880"),
        ("BytesDownloaded", "1947372720"),
        ("BytesToStage", "8471095333"),
        ("BytesStaged", "0"),
    ])
}

fn installed() -> String {
    acf(&[
        ("appid", "35140"),
        ("name", "Batman: Arkham Asylum GOTY Edition"),
        ("StateFlags", "4"),
        ("installdir", "Batman Arkham Asylum GOTY"),
        ("buildid", "1234"),
        ("TargetBuildID", "1234"),
        ("BytesToDownload", "7789490880"),
        ("BytesDownloaded", "7789490880"),
        ("BytesToStage", "8471095333"),
        ("BytesStaged", "8471095333"),
    ])
}

/// `fs.mkdtemp(join(tmpdir(), 'playout-installs-'))`; removed when dropped.
fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-installs-")
        .tempdir()
        .expect("a temp dir")
}

fn mkdirs(path: impl AsRef<Path>) {
    std::fs::create_dir_all(path).expect("create folders");
}

fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    std::fs::write(path, content).expect("write a file");
}

/// `fs.appendFile(file, text)`.
fn append(path: impl AsRef<Path>, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .expect("open to append");
    file.write_all(text.as_bytes()).expect("append");
}

/// `toBeCloseTo(expected, 0)`: within 0.5.
fn close_to(actual: Option<f64>, expected: f64) -> bool {
    actual.is_some_and(|value| (value - expected).abs() < 0.5)
}

fn state_of(result: &Option<ProbeResult>) -> Option<InstallState> {
    result.as_ref().and_then(|r| r.state)
}

// ---------------------------------------------------------------------------------------------------------------
// steam progress
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn reads_the_percent_from_the_bytes_while_downloading_and_done_from_fully_installed() {
    let mid = parse_acf_progress(&mid_download()).expect("a manifest");
    assert_eq!(mid.app_id, 35140);
    assert_eq!(mid.state_flags, 1026);
    assert_eq!(mid.bytes_to_download, 7789490880);
    assert_eq!(mid.bytes_downloaded, 1947372720);
    let progress = progress_from_acf(&mid, false);
    assert_eq!(progress.state, Some(InstallState::Downloading));
    assert!(close_to(progress.percent, 25.0));
    assert_eq!(progress.bytes_done, Some(1947372720));
    assert_eq!(progress.bytes_total, Some(7789490880));
    assert_eq!(
        progress_from_acf(
            &AcfProgress {
                bytes_downloaded: 0,
                ..mid.clone()
            },
            false
        )
        .state,
        Some(InstallState::Queued)
    );
    assert_eq!(
        progress_from_acf(
            &AcfProgress {
                state_flags: 1026 | 512,
                ..mid.clone()
            },
            false
        )
        .message
        .as_deref(),
        Some("Paused in Steam")
    );
    let staging = progress_from_acf(
        &AcfProgress {
            bytes_downloaded: mid.bytes_to_download,
            bytes_staged: 4235547666,
            ..mid.clone()
        },
        false,
    );
    assert_eq!(staging.state, Some(InstallState::Installing));
    assert!(close_to(staging.percent, 50.0));

    let done = parse_acf_progress(&installed()).expect("a manifest");
    let finished = progress_from_acf(&done, true);
    assert_eq!(finished.state, Some(InstallState::Installing));
    assert_eq!(finished.percent, Some(100.0));
    assert_eq!(finished.complete, Some(true));
    assert_eq!(progress_from_acf(&done, false).complete, None);
    // Stale Bytes* keys from the last update are not progress once bit 4 is set and the builds agree.
    assert_eq!(
        progress_from_acf(
            &AcfProgress {
                bytes_downloaded: 10,
                ..done.clone()
            },
            true
        )
        .complete,
        Some(true)
    );
    let other_target = progress_from_acf(
        &AcfProgress {
            target_build_id: 1300,
            ..done.clone()
        },
        true,
    );
    assert_eq!(other_target.state, Some(InstallState::Installing));
    assert_eq!(other_target.percent, Some(99.0));
    assert_eq!(
        progress_from_acf(
            &AcfProgress {
                state_flags: 2048,
                ..done.clone()
            },
            true
        )
        .cancelled,
        Some(true)
    );
    assert!(parse_acf_progress("\"Other\" { }").is_none());
    assert!(parse_acf_progress("\"AppState\" { \"appid\" \"unterminated").is_none());
    // Bit 4 set mid-download (1030 UpdateStarted|FullyInstalled|UpdateRequired, buildid 0): still in flight, so
    // the confirming scan must not end the watch even though the common folder already exists.
    let early = progress_from_acf(
        &AcfProgress {
            state_flags: 1030,
            build_id: 0,
            target_build_id: 777,
            bytes_downloaded: 10,
            ..mid.clone()
        },
        true,
    );
    assert_eq!(early.state, Some(InstallState::Downloading));
    assert_eq!(early.in_flight, Some(true));
    assert_eq!(early.complete, None);
    assert!(early.percent.is_some_and(|percent| percent < 1.0));
    let paused = progress_from_acf(
        &AcfProgress {
            state_flags: 1542,
            build_id: 0,
            ..mid.clone()
        },
        true,
    );
    assert_eq!(paused.message.as_deref(), Some("Paused in Steam"));
    assert_eq!(paused.in_flight, Some(true));
    // An update bit on an installed build (1028 = UpdateStarted|FullyInstalled) is in flight too.
    assert_eq!(
        progress_from_acf(
            &AcfProgress {
                state_flags: 1028,
                ..done.clone()
            },
            true
        )
        .complete,
        None
    );
    assert_eq!(progress_from_acf(&done, true).in_flight, None);
}

fn libraries(list: Vec<PathBuf>) -> super::steam_progress::SteamLibraries {
    Arc::new(move || {
        let list = list.clone();
        async move { list }.boxed()
    })
}

#[tokio::test]
async fn polls_every_library_folder_and_reports_a_vanished_manifest_as_cancelled() {
    let dir = temp_dir();
    let lib1 = dir.path().join("lib1");
    let lib2 = dir.path().join("lib2");
    mkdirs(lib1.join("steamapps"));
    mkdirs(
        lib2.join("steamapps")
            .join("common")
            .join("Batman Arkham Asylum GOTY"),
    );
    let probe = create_steam_probe(SteamProbeDeps {
        app_id: 35140,
        libraries: libraries(vec![lib1.clone(), lib2.clone()]),
    });
    assert_eq!(probe().await, None);
    let manifest = lib2.join("steamapps").join("appmanifest_35140.acf");
    write(&manifest, mid_download());
    let downloading = probe().await.expect("a result");
    assert_eq!(downloading.state, Some(InstallState::Downloading));
    assert_eq!(downloading.bytes_done, Some(1947372720));
    write(&manifest, installed());
    let complete = probe().await.expect("a result");
    assert_eq!(complete.state, Some(InstallState::Installing));
    assert_eq!(complete.complete, Some(true));
    // Absent once or twice (the `.acf.tmp` rename, a locked commit) is not cancelled yet; three times is.
    std::fs::remove_file(&manifest).expect("remove the manifest");
    let once = probe().await.expect("a result");
    assert_eq!(once.state, Some(InstallState::Installing));
    assert_eq!(once.complete, Some(true));
    assert_eq!(probe().await.and_then(|r| r.cancelled), None);
    assert_eq!(probe().await.and_then(|r| r.cancelled), Some(true));
}

#[tokio::test]
async fn retries_a_torn_manifest_read_instead_of_reporting_the_install_cancelled() {
    let dir = temp_dir();
    let lib = dir.path().join("lib");
    let steamapps = lib.join("steamapps");
    mkdirs(&steamapps);
    let probe = create_steam_probe(SteamProbeDeps {
        app_id: 35140,
        libraries: libraries(vec![lib.clone()]),
    });
    let manifest = steamapps.join("appmanifest_35140.acf");
    write(&manifest, mid_download());
    let first = probe().await;
    assert_eq!(state_of(&first), Some(InstallState::Downloading));
    // Steam is half-way through rewriting the file: the previous result stands.
    write(&manifest, &mid_download()[..40]);
    assert_eq!(probe().await, first);
    assert_eq!(probe().await, first);
    write(&manifest, installed());
    mkdirs(steamapps.join("common").join("Batman Arkham Asylum GOTY"));
    assert_eq!(probe().await.and_then(|r| r.complete), Some(true));
    // The downloading folder alone (manifest not written yet) keeps the watch alive wherever the check runs.
    std::fs::remove_file(&manifest).expect("remove the manifest");
    mkdirs(steamapps.join("downloading").join("35140"));
    let folder_only = probe().await.expect("a result");
    assert_eq!(folder_only.state, Some(InstallState::Downloading));
    assert_eq!(folder_only.in_flight, Some(true));
}

// ---------------------------------------------------------------------------------------------------------------
// gog progress
// ---------------------------------------------------------------------------------------------------------------

const LINES: [&str; 8] = [
    "2026-11-01 07:58:01.000 [Information][ 1234] [TID 1][galaxy_client]: Adding job ProductInstall (1454587428) id: 7 state: Scheduled",
    "2026-11-01 07:58:02.000 [Information][ 1234] [TID 1][galaxy_client]: Storing new ProductState for product 1454587428 => operation state: installing, installation state: none.",
    "2026-11-01 07:58:03.000 [Information][ 1234] [TID 1][galaxy_client]: Job 'ProductInstall (1454587428) id: 7 state: Running' state changed",
    "2026-11-01 07:58:04.000 [Information][ 1234] [TID 1][galaxy_client]: Initializing download for product 1454587428 (buildId 1, language en, 0 DLCs), files to download 4 (uncompressed size 123456); target file count 4 ...",
    "2026-11-01 07:58:05.000 [Information][ 1234] [TID 1][galaxy_client]: Marking file 'a.bin' as complete.",
    "2026-11-01 07:58:06.000 [Information][ 1234] [TID 1][galaxy_client]: Marking file 'b.bin' as complete.",
    "2026-11-01 07:58:07.000 [Information][ 1234] [TID 1][galaxy_client]: Writing C:\\Games\\X\\goggame-galaxyFileList.ini for gameId 1454587428",
    "2026-11-01 07:58:08.000 [Information][ 1234] [TID 1][galaxy_client]: Changing installation state of product 1454587428 from none to installed",
];

const UNINSTALL_LINE: &str =
    "x [galaxy_client]: Scheduling game 1454587428 (1454587428) uninstallation";

#[test]
fn walks_the_job_lifecycle_and_counts_files() {
    let mut state = empty_galaxy_state();
    assert_eq!(progress_from_galaxy_state(&state), None);
    apply_galaxy_log_line(&mut state, LINES[0], "1454587428");
    assert_eq!(
        state_of(&progress_from_galaxy_state(&state)),
        Some(InstallState::Queued)
    );
    for line in &LINES[1..6] {
        apply_galaxy_log_line(&mut state, line, "1454587428");
    }
    let downloading = progress_from_galaxy_state(&state).expect("a result");
    assert_eq!(downloading.state, Some(InstallState::Downloading));
    assert_eq!(downloading.percent, Some(50.0));
    assert_eq!(downloading.bytes_total, Some(123456));
    apply_galaxy_log_line(&mut state, LINES[6], "1454587428");
    let finalizing = progress_from_galaxy_state(&state).expect("a result");
    assert_eq!(finalizing.state, Some(InstallState::Installing));
    assert_eq!(finalizing.percent, Some(99.0));
    apply_galaxy_log_line(&mut state, LINES[7], "1454587428");
    let done = progress_from_galaxy_state(&state).expect("a result");
    assert_eq!(done.state, Some(InstallState::Installing));
    assert_eq!(done.percent, Some(100.0));
    assert_eq!(done.complete, Some(true));
    // Another product's lines are ignored.
    let mut other = empty_galaxy_state();
    assert!(!apply_galaxy_log_line(
        &mut other,
        &LINES[0].replacen("1454587428", "999", 1),
        "1454587428"
    ));
    let mut cancelled = empty_galaxy_state();
    apply_galaxy_log_line(&mut cancelled, UNINSTALL_LINE, "1454587428");
    assert_eq!(
        progress_from_galaxy_state(&cancelled).and_then(|r| r.cancelled),
        Some(true)
    );
}

#[tokio::test]
async fn tails_the_log_file_across_appends() {
    let dir = temp_dir();
    let file = dir.path().join("GalaxyClient.log");
    write(&file, "old line\n");
    let probe = create_gog_probe(GogProbeDeps {
        product_id: "1454587428".to_string(),
        log_file: file.clone(),
        tail: None,
    });
    assert_eq!(probe().await, None);
    append(&file, &(LINES[..4].join("\n") + "\n"));
    let downloading = probe().await.expect("a result");
    assert_eq!(downloading.state, Some(InstallState::Downloading));
    assert_eq!(downloading.percent, Some(0.0));
    append(&file, &(LINES[4..].join("\n") + "\n"));
    assert_eq!(probe().await.and_then(|r| r.complete), Some(true));
}

#[tokio::test]
async fn an_anchored_tail_skips_what_the_client_logged_before_the_hand_off() {
    let dir = temp_dir();
    let file = dir.path().join("GalaxyClient.log");
    // The previous session uninstalled the same product: with a lookback this line would cancel the new watch.
    write(&file, format!("{UNINSTALL_LINE}\n"));
    // The default lookback replays it at the first probe...
    let replayed = create_gog_probe(GogProbeDeps {
        product_id: "1454587428".to_string(),
        log_file: file.clone(),
        tail: None,
    });
    assert_eq!(replayed().await.and_then(|r| r.cancelled), Some(true));
    // ...while the anchored tail the install service builds before the hand-off starts after it.
    let tail = create_log_tail(
        &file,
        CreateLogTailOptions {
            lookback_bytes: Some(0),
        },
    );
    assert_eq!(tail.read_new().await, Vec::<String>::new());
    let probe = create_gog_probe(GogProbeDeps {
        product_id: "1454587428".to_string(),
        log_file: file.clone(),
        tail: Some(tail),
    });
    assert_eq!(probe().await, None);
    append(&file, &(LINES[..4].join("\n") + "\n"));
    assert_eq!(state_of(&probe().await), Some(InstallState::Downloading));
}

#[tokio::test]
async fn log_tail_restarts_after_truncation_and_keeps_partial_lines() {
    let dir = temp_dir();
    let file = dir.path().join("tail.log");
    write(&file, "a\nb");
    let tail = create_log_tail(
        &file,
        CreateLogTailOptions {
            lookback_bytes: Some(1024),
        },
    );
    assert_eq!(tail.read_new().await, vec!["a".to_string()]);
    append(&file, "c\nd\n");
    assert_eq!(
        tail.read_new().await,
        vec!["bc".to_string(), "d".to_string()]
    );
    write(&file, "z\n");
    assert_eq!(tail.read_new().await, vec!["z".to_string()]);
}

// ---------------------------------------------------------------------------------------------------------------
// ea progress
// ---------------------------------------------------------------------------------------------------------------

fn ea_ids() -> EaInstallIds {
    EaInstallIds {
        offer_id: Some("Origin.OFR.50.0001139".to_string()),
        slug: Some("the-sims-3".to_string()),
        software_id: Some("Origin.SFT.50.0000456".to_string()),
        content_id: None,
    }
}

#[test]
fn reads_bytes_rate_and_eta_the_status_json_and_the_installed_line() {
    let ids = ea_ids();
    let mut state = empty_ea_state();
    assert_eq!(progress_from_ea_state(&state), None);
    apply_ea_log_line(
        &mut state,
        "1\t2026-10-24T10:00:00\t1\t2\tINFO\t(sendInstallStatus)\tWe will emit onGameStatusUpdated signal to SPA: [{\"gameStatus\":{\"installed\":false,\"installing\":true},\"installInfo\":{\"installStatusString\":\"QUEUED\"},\"offerId\":\"Origin.OFR.50.0001139\"}]",
        &ids,
    );
    assert_eq!(
        state_of(&progress_from_ea_state(&state)),
        Some(InstallState::Queued)
    );
    apply_ea_log_line(
        &mut state,
        "2\t..\t1\t2\tINFO\t(eax::ui::GamesManagerProxy::getDownloadProgress)\treceived download progress downloaded = [6702985622], Kb/s = [33629.2], timeRemaining = [2.7375042], offer = [Origin.OFR.50.0001139]",
        &ids,
    );
    let active = progress_from_ea_state(&state).expect("a result");
    assert_eq!(active.state, Some(InstallState::Downloading));
    assert_eq!(active.bytes_done, Some(6702985622));
    assert!(active.bytes_total.is_some_and(|total| total > 6702985622));
    assert!(active.percent.is_some_and(|percent| percent > 90.0));
    assert!(!apply_ea_log_line(
        &mut state,
        "received download progress downloaded = [1], Kb/s = [1], timeRemaining = [1], offer = [Origin.OFR.50.0009999]",
        &ids,
    ));
    apply_ea_log_line(
        &mut state,
        "3\t..\t1\t2\tINFO\t(eax::domain::model::content::InstallStore::updateInfos)\tIS update: set installInfo for softwareId=[Origin.SFT.50.0000456] baseSlug=[the-sims-3] installedStatus=[Installed]",
        &ids,
    );
    let done = progress_from_ea_state(&state).expect("a result");
    assert_eq!(done.state, Some(InstallState::Installing));
    assert_eq!(done.percent, Some(100.0));
    assert_eq!(done.complete, Some(true));
}

#[tokio::test]
async fn tails_ea_desktop_verbose_log() {
    let dir = temp_dir();
    let file = dir.path().join("EADesktopVerbose.log");
    write(&file, "");
    let probe = create_ea_probe(EaProbeDeps {
        ids: ea_ids(),
        log_file: file.clone(),
        tail: None,
    });
    assert_eq!(probe().await, None);
    append(
        &file,
        "x\treceived download progress downloaded = [100], Kb/s = [10], timeRemaining = [10], offer = [Origin.OFR.50.0001139]\n",
    );
    let active = probe().await.expect("a result");
    assert_eq!(active.state, Some(InstallState::Downloading));
    assert_eq!(active.bytes_done, Some(100));
    assert_eq!(active.bytes_total, Some(100100));
}

// ---------------------------------------------------------------------------------------------------------------
// epic progress
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn measures_the_install_folder_against_install_size_and_reports_completion() {
    let dir = temp_dir();
    let manifests = dir.path().join("Manifests");
    let install = dir.path().join("Games").join("AlanWake");
    mkdirs(&manifests);
    mkdirs(install.join(".egstore"));
    let probe = create_epic_probe(EpicProbeDeps {
        app_name: "AlanWake".to_string(),
        manifests_dir: manifests.clone(),
    });
    assert_eq!(probe().await, None);
    let item = |incomplete: bool| {
        json!({
            "AppName": "AlanWake",
            "InstallLocation": install.to_string_lossy(),
            "InstallSize": 1000,
            "LaunchExecutable": "Game.exe",
            "bIsIncompleteInstall": incomplete
        })
        .to_string()
    };
    write(manifests.join("ABC.item"), item(true));
    write(
        manifests.join("OTHER.item"),
        json!({ "AppName": "Other", "bIsIncompleteInstall": false }).to_string(),
    );
    write(install.join(".egstore").join("chunk"), vec![0u8; 900]);
    write(install.join("data.pak"), vec![0u8; 250]);
    let downloading = probe().await.expect("a result");
    assert_eq!(downloading.state, Some(InstallState::Downloading));
    assert_eq!(downloading.percent, Some(25.0));
    assert_eq!(downloading.bytes_done, Some(250));
    assert_eq!(downloading.bytes_total, Some(1000));
    write(manifests.join("ABC.item"), item(false));
    assert_eq!(probe().await.expect("a result").complete, None);
    write(install.join("Game.exe"), "MZ");
    let done = probe().await.expect("a result");
    assert_eq!(done.state, Some(InstallState::Installing));
    assert_eq!(done.percent, Some(100.0));
    assert_eq!(done.complete, Some(true));
    std::fs::remove_file(manifests.join("ABC.item")).expect("remove the manifest");
    assert_eq!(probe().await.and_then(|r| r.cancelled), Some(true));
    let bare = progress_from_item(
        &EpicItemManifest {
            b_is_incomplete_install: Some(true),
            ..Default::default()
        },
        10,
        false,
    );
    assert_eq!(bare.state, Some(InstallState::Downloading));
    assert_eq!(bare.bytes_done, Some(10));
}

/// Not in the TS tests: `path.join` kept the executable below the install folder, `Path::join` does not.
#[tokio::test]
async fn finds_a_launch_executable_written_with_a_leading_separator_in_the_install_folder() {
    let dir = temp_dir();
    let manifests = dir.path().join("Manifests");
    let install = dir.path().join("Games").join("AlanWake");
    mkdirs(&manifests);
    mkdirs(install.join("Bin"));
    write(install.join("Bin").join("Game.exe"), "MZ");
    write(
        manifests.join("ABC.item"),
        json!({
            "AppName": "AlanWake",
            "InstallLocation": install.to_string_lossy(),
            "InstallSize": 1000,
            "LaunchExecutable": "/Bin/Game.exe",
            "bIsIncompleteInstall": false
        })
        .to_string(),
    );
    let probe = create_epic_probe(EpicProbeDeps {
        app_name: "AlanWake".to_string(),
        manifests_dir: manifests,
    });
    let done = probe().await.expect("a result");
    assert_eq!(done.state, Some(InstallState::Installing));
    assert_eq!(done.complete, Some(true));
}

// ---------------------------------------------------------------------------------------------------------------
// battlenet progress
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn maps_update_progress_handshakes_and_playable_products() {
    assert_eq!(
        progress_from_product_db(&ProductDbView::default(), "wow", false),
        None
    );
    assert_eq!(
        progress_from_product_db(&ProductDbView::default(), "wow", true).and_then(|r| r.cancelled),
        Some(true)
    );
    let handshake = ProductDbView {
        active_installs: vec![ActiveInstallView {
            product: Some("WoW".to_string()),
            uid: Some("wow_enus".to_string()),
        }],
        ..Default::default()
    };
    assert_eq!(
        state_of(&progress_from_product_db(&handshake, "wow", false)),
        Some(InstallState::Queued)
    );
    let downloading = ProductDbView {
        product_installs: vec![ProductInstallView {
            uid: Some("wow_enus".to_string()),
            product_code: Some("WoW".to_string()),
            cached_product_state: Some(CachedProductStateView {
                base_product_state: Some(BaseProductStateView {
                    installed: Some(false),
                    playable: Some(false),
                    update_complete: None,
                }),
                update_progress: Some(UpdateProgressView {
                    progress: Some(0.42),
                    total_to_download: Some(1000),
                    download_remaining: Some(580),
                }),
            }),
            product_operations: Some(ProductOperationsView {
                active_operation: Some(ActiveOperation::Number(0)),
            }),
        }],
        ..Default::default()
    };
    let result = progress_from_product_db(&downloading, "wow", true).expect("a result");
    assert_eq!(result.state, Some(InstallState::Downloading));
    assert_eq!(result.percent, Some(42.0));
    assert_eq!(result.bytes_done, Some(420));
    assert_eq!(result.bytes_total, Some(1000));
    let playable = ProductDbView {
        product_installs: vec![ProductInstallView {
            uid: Some("wow_enus".to_string()),
            cached_product_state: Some(CachedProductStateView {
                base_product_state: Some(BaseProductStateView {
                    installed: Some(true),
                    playable: Some(true),
                    update_complete: None,
                }),
                update_progress: None,
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let result = progress_from_product_db(&playable, "wow", true).expect("a result");
    assert_eq!(result.state, Some(InstallState::Installing));
    assert_eq!(result.percent, Some(100.0));
    assert_eq!(result.complete, Some(true));
}

#[tokio::test]
async fn decodes_a_product_db_written_with_the_schema() {
    // PORT-NOTE: TS encoded the file with protobufjs from the providers' schema text (`productDbType()`); here it
    // is encoded with the reader's own message structs, which carry the same field numbers (and `settings`, which
    // the reader skips).
    let message = wire::ProductDb {
        product_installs: vec![wire::ProductInstall {
            uid: Some("pro".to_string()),
            product_code: Some("Pro".to_string()),
            settings: Some(wire::UserSettings {
                install_path: Some("C:/Games/Overwatch".to_string()),
            }),
            cached_product_state: Some(wire::CachedProductState {
                base_product_state: Some(wire::BaseProductState {
                    installed: Some(false),
                    playable: Some(false),
                    update_complete: None,
                }),
                update_progress: Some(wire::UpdateProgress {
                    progress: Some(0.1),
                    total_to_download: Some(200),
                    download_remaining: Some(180),
                }),
            }),
            product_operations: Some(wire::ProductOperations {
                active_operation: Some(0),
            }),
        }],
        active_installs: Vec::new(),
    };
    let dir = temp_dir();
    let file = dir.path().join("product.db");
    write(&file, message.encode_to_vec());
    let probe = create_battlenet_probe(BattlenetProbeDeps {
        uid: "pro".to_string(),
        db_path: file,
    });
    let result = probe().await.expect("a result");
    assert_eq!(result.state, Some(InstallState::Downloading));
    assert_eq!(result.percent, Some(10.0));
    assert_eq!(result.bytes_done, Some(20));
    assert_eq!(result.bytes_total, Some(200));
    let missing = create_battlenet_probe(BattlenetProbeDeps {
        uid: "pro".to_string(),
        db_path: dir.path().join("missing.db"),
    });
    assert_eq!(missing().await, None);
}

// ---------------------------------------------------------------------------------------------------------------
// xbox and ubisoft progress
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn finds_the_xbox_games_folder_by_its_letters_and_reports_its_growth() {
    let dir = temp_dir();
    let root = dir.path().join("XboxGames");
    mkdirs(&root);
    let roots = vec![root.clone()];
    let probe = create_xbox_probe(XboxProbeDeps {
        title: "Conker: Live and Reloaded".to_string(),
        bytes_total: Some(1000),
        roots: Some(Arc::new(move || {
            let roots = roots.clone();
            async move { roots }.boxed()
        })),
    });
    assert_eq!(probe().await, None);
    let content = root.join("Conker- Live and Reloaded").join("Content");
    mkdirs(&content);
    write(content.join("a.bin"), vec![0u8; 300]);
    let growing = probe().await.expect("a result");
    assert_eq!(growing.state, Some(InstallState::Downloading));
    assert_eq!(growing.bytes_done, Some(300));
    assert_eq!(growing.bytes_total, Some(1000));
    assert_eq!(growing.percent, Some(30.0));
    std::fs::remove_dir_all(root.join("Conker- Live and Reloaded")).expect("remove the folder");
    assert_eq!(probe().await.and_then(|r| r.cancelled), Some(true));
    assert_eq!(
        folder_key("Halo: The Master Chief Collection"),
        "halothemasterchiefcollection"
    );
}

#[tokio::test]
async fn reads_the_ubisoft_install_key_and_the_state_file_marker() {
    let dir = temp_dir();
    let install = dir.path().join("Ubi").join("Game");
    mkdirs(&install);
    let present = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let install_dir = install.to_string_lossy().replace('\\', "/") + "/";
    let read_key: ReadRegistryKeyFn = {
        let present = present.clone();
        let reads = reads.clone();
        Arc::new(
            move |_hive: RegistryHive, path: String, _options: ReadRegistryKeyOptions| {
                reads.fetch_add(1, Ordering::SeqCst);
                let key: Option<RegistryKey> =
                    if present.load(Ordering::SeqCst) && path.ends_with("\\5595") {
                        Some(
                            serde_json::from_value(json!({
                                "name": path,
                                "leaf": "5595",
                                "values": { "InstallDir": install_dir },
                                "subkeys": []
                            }))
                            .expect("a registry key"),
                        )
                    } else {
                        None
                    };
                async move { key }.boxed()
            },
        )
    };
    let probe = create_ubisoft_probe(UbisoftProbeDeps {
        id: "5595".to_string(),
        read_key: Some(read_key),
    });
    assert_eq!(probe().await, None);
    present.store(true, Ordering::SeqCst);
    write(install.join("data.forge"), vec![0u8; 64]);
    let downloading = probe().await.expect("a result");
    assert_eq!(downloading.state, Some(InstallState::Downloading));
    assert_eq!(downloading.bytes_done, Some(64));
    write(install.join("uplay_install.state"), [0x0au8, 0x01]);
    let done = probe().await.expect("a result");
    assert_eq!(done.state, Some(InstallState::Installing));
    assert_eq!(done.percent, Some(100.0));
    assert_eq!(done.complete, Some(true));
    // The InstallDir is cached after the first hit (no registry read per probe); an uninstall removes the folder.
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    present.store(false, Ordering::SeqCst);
    std::fs::remove_dir_all(&install).expect("remove the install folder");
    assert_eq!(probe().await.and_then(|r| r.cancelled), Some(true));
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    assert_eq!(
        progress_from_state(5, Some(0x08)).state,
        Some(InstallState::Downloading)
    );
}
