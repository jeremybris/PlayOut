//! The wiring main_process.rs gives Compress games automatically: what holds a game back, before and while it
//! compresses.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::{Game, SourceId};
use serde_json::json;

use super::auto_compress_checks::{
    create_auto_compress_checks, folder_activity, folder_created_at, steam_manifest_busy,
    steam_manifest_path, AutoCompressCheckDeps, AutoCompressChecks,
};
use crate::i18n::t_main;

const STEAM_DIR: &str = "D:\\SteamLibrary\\steamapps\\common\\Portal 2";
const ACF: &str = "D:\\SteamLibrary\\steamapps\\appmanifest_620.acf";

fn game() -> Game {
    serde_json::from_value(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "pc",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "installDir": STEAM_DIR,
        "launch": { "kind": "uri", "uri": "steam://run/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a valid game")
}

fn acf(flags: u32) -> String {
    format!("\"AppState\"\n{{\n\t\"appid\"\t\t\"620\"\n\t\"StateFlags\"\t\t\"{flags}\"\n}}\n")
}

/// The checks with nothing going on but what `over` changes; `manifest`: the text of ACF, the only file there is.
fn checks_with(
    over: impl FnOnce(&mut AutoCompressCheckDeps),
    manifest: Option<String>,
) -> AutoCompressChecks {
    let mut deps = AutoCompressCheckDeps {
        running_game_id: Arc::new(|| None),
        tracked_game_ids: Arc::new(Vec::new),
        downloading_game_ids: Arc::new(Vec::new),
        emulation_moving: Arc::new(|| false),
        upgrade_running: Arc::new(|| false),
        convert_running: Arc::new(|| async { false }.boxed()),
        steam_app_id: Arc::new(|g: &Game| {
            if g.source == SourceId::Steam {
                g.external_id.parse().ok()
            } else {
                None
            }
        }),
        read_file: Some(Arc::new(move |path: &Path| {
            let text = manifest.clone().filter(|_| path == Path::new(ACF));
            async move { text.ok_or_else(|| anyhow::anyhow!("ENOENT")) }.boxed()
        })),
    };
    over(&mut deps);
    create_auto_compress_checks(deps)
}

fn checks(over: impl FnOnce(&mut AutoCompressCheckDeps)) -> AutoCompressChecks {
    checks_with(over, None)
}

fn w(key: &str) -> Option<String> {
    Some(t_main(&format!("mainApp.autoCompressWait.{key}"), None))
}

fn ids(id: &'static str) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
    Arc::new(move || vec![id.to_string()])
}

// --- auto compress checks ---

// Windows paths: elsewhere `\` separates nothing.
#[cfg(windows)]
#[test]
fn finds_a_steam_games_appmanifest_beside_its_steamapps_common_folder() {
    assert_eq!(steam_manifest_path(STEAM_DIR, "620"), PathBuf::from(ACF));
}

#[cfg(not(windows))]
#[test]
fn finds_a_steam_games_appmanifest_beside_its_steamapps_common_folder() {
    assert_eq!(
        steam_manifest_path("/games/steamapps/common/Portal 2", "620"),
        PathBuf::from("/games/steamapps/appmanifest_620.acf")
    );
}

#[test]
fn reads_the_appmanifest_flags_installed_with_an_update_waiting_is_idle_anything_else_is_busy() {
    assert!(!steam_manifest_busy(&acf(4)));
    assert!(!steam_manifest_busy(&acf(6)));
    // Downloading / update started / paused part way / running.
    assert!(steam_manifest_busy(&acf(1026)));
    assert!(steam_manifest_busy(&acf(1030)));
    assert!(steam_manifest_busy(&acf(1542)));
    assert!(steam_manifest_busy(&acf(68)));
    assert!(!steam_manifest_busy("\"AppState\" {}"));
}

#[cfg(windows)]
#[tokio::test]
async fn a_steam_game_waits_while_its_appmanifest_shows_steam_writing_it_and_its_compress_stops() {
    let busy = checks_with(|_| {}, Some(acf(1026)));
    assert_eq!(busy.game_wait_reason(&game()).await, w("steamWriting"));
    assert_eq!(busy.stop_reason(&game()).await, w("steamWriting"));
    let idle = checks_with(|_| {}, Some(acf(4)));
    assert_eq!(idle.game_wait_reason(&game()).await, None);
    assert_eq!(idle.stop_reason(&game()).await, None);
    // No manifest (another store, or none found): nothing to wait for.
    assert_eq!(checks(|_| {}).game_wait_reason(&game()).await, None);
    let mut epic = game();
    epic.source = SourceId::Epic;
    assert_eq!(busy.game_wait_reason(&epic).await, None);
}

#[tokio::test]
async fn a_game_waits_while_its_install_is_tracked_or_downloading_in_the_install_queue() {
    let tracked = checks(|d| d.tracked_game_ids = ids("steam:620"));
    assert_eq!(tracked.game_wait_reason(&game()).await, w("installTracked"));
    let downloading = checks(|d| d.downloading_game_ids = ids("steam:620"));
    assert_eq!(
        downloading.game_wait_reason(&game()).await,
        w("downloading")
    );
    let other = checks(|d| d.downloading_game_ids = ids("steam:1"));
    assert_eq!(other.game_wait_reason(&game()).await, None);
}

#[tokio::test]
async fn every_game_waits_while_a_game_runs_the_emulation_folder_moves_an_upgrade_or_a_convert_run_runs(
) {
    assert_eq!(checks(|_| {}).busy_reason().await, None);
    let running = checks(|d| d.running_game_id = Arc::new(|| Some("steam:1".to_string())));
    assert_eq!(running.busy_reason().await, w("gameRunning"));
    let moving = checks(|d| d.emulation_moving = Arc::new(|| true));
    assert_eq!(moving.busy_reason().await, w("emulationMoving"));
    let upgrade = checks(|d| d.upgrade_running = Arc::new(|| true));
    assert_eq!(upgrade.busy_reason().await, w("upgradeRunning"));
    let convert = checks(|d| d.convert_running = Arc::new(|| async { true }.boxed()));
    assert_eq!(convert.busy_reason().await, w("convertRunning"));
    // A game started while it compresses stops the compress.
    assert_eq!(running.stop_reason(&game()).await, w("gameRunning"));
}

// --- folder activity ---

#[tokio::test]
async fn counts_files_and_bytes_through_subfolders_and_tells_when_the_folder_was_made() {
    let tmp = tempfile::Builder::new()
        .prefix("playout-autocompress-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("bin")).unwrap();
    std::fs::write(dir.join("game.exe"), "abcd").unwrap();
    std::fs::write(dir.join("bin").join("data.pak"), "123456").unwrap();
    let a = folder_activity(dir).await.unwrap();
    assert_eq!((a.files, a.bytes), (2, 10));
    assert!(a.newest > 0.0);
    assert!(folder_created_at(dir).await.unwrap() > 0);
    assert_eq!(folder_activity(&dir.join("missing")).await, None);
    assert_eq!(folder_created_at(&dir.join("missing")).await, None);
}
