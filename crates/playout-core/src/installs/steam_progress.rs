//! Steam install progress (grade: measured, docs/research/store-accounts.md §1.6): appmanifest_<appid>.acf in every
//! library folder. The manifest is in flight while any update bit is set (UpdateRequired, UpdateRunning,
//! UpdatePaused, UpdateStarted, Preallocating, Downloading, Staging, Committing), while `buildid` is still 0 (a
//! fresh install gets its build id at the commit) or while the target build differs from the installed one; bit 4
//! (FullyInstalled) alone proves nothing, Steam sets it early (StateFlags 1030 / 1542 mid-download). Download % =
//! BytesDownloaded / BytesToDownload, then BytesStaged / BytesToStage. Done = bit 4, a build id, no update bit and
//! the install folder; the manifest absent on three consecutive probes together with steamapps\downloading\<appid>
//! means cancelled (a torn or locked read is retried, never reported).

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::types::InstallState;
use tokio::sync::Mutex;

use super::tracker::{InstallProbe, ProbeResult};
use crate::i18n::t_main;
use crate::util::fs::{is_directory, list_dir, read_text_if_exists, stat_safe};
use crate::util::text::js_trim;
use crate::util::vdf::{parse_vdf, vdf_get, vdf_number, vdf_string};

pub const STATE_UPDATE_REQUIRED: i64 = 2;
pub const STATE_FULLY_INSTALLED: i64 = 4;
pub const STATE_UPDATE_RUNNING: i64 = 256;
pub const STATE_UPDATE_PAUSED: i64 = 512;
pub const STATE_UPDATE_STARTED: i64 = 1024;
pub const STATE_UNINSTALLING: i64 = 2048;
pub const STATE_PREALLOCATING: i64 = 524288;
pub const STATE_DOWNLOADING: i64 = 1048576;
pub const STATE_STAGING: i64 = 2097152;
pub const STATE_COMMITTING: i64 = 4194304;
/// Any of these says Steam is still working on the app, whatever bit 4 says.
pub const STATE_IN_FLIGHT_BITS: i64 = STATE_UPDATE_REQUIRED
    | STATE_UPDATE_RUNNING
    | STATE_UPDATE_PAUSED
    | STATE_UPDATE_STARTED
    | STATE_PREALLOCATING
    | STATE_DOWNLOADING
    | STATE_STAGING
    | STATE_COMMITTING;
/// A manifest must be absent on this many consecutive probes before the install counts as cancelled.
pub const MISSING_PROBES_FOR_CANCEL: u32 = 3;

/// PORT-NOTE: the TS fields were JS numbers; a manifest only ever holds whole numbers there, so they are integers
/// here (text that is a number with a fraction is cut to its whole part).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcfProgress {
    pub app_id: i64,
    pub state_flags: i64,
    pub install_dir: String,
    pub bytes_to_download: i64,
    pub bytes_downloaded: i64,
    pub bytes_to_stage: i64,
    pub bytes_staged: i64,
    pub build_id: i64,
    pub target_build_id: i64,
}

/// Parse the progress-relevant fields of an appmanifest; `None` without an AppState block or app id.
pub fn parse_acf_progress(text: &str) -> Option<AcfProgress> {
    let root = parse_vdf(text).ok()?;
    let state = vdf_get(&root, &["AppState"])?;
    if !state.is_object() {
        return None;
    }
    let app_id = vdf_number(vdf_get(state, &["appid"]))?;
    if app_id.fract() != 0.0 || app_id <= 0.0 {
        return None;
    }
    let num = |key: &str| -> i64 { vdf_number(vdf_get(state, &[key])).unwrap_or(0.0) as i64 };
    Some(AcfProgress {
        app_id: app_id as i64,
        state_flags: num("StateFlags"),
        install_dir: js_trim(&vdf_string(vdf_get(state, &["installdir"])).unwrap_or_default())
            .to_string(),
        bytes_to_download: num("BytesToDownload"),
        bytes_downloaded: num("BytesDownloaded"),
        bytes_to_stage: num("BytesToStage"),
        bytes_staged: num("BytesStaged"),
        build_id: num("buildid"),
        target_build_id: num("TargetBuildID"),
    })
}

fn pct(done: i64, total: i64) -> f64 {
    ((done as f64 / total as f64) * 100.0).clamp(0.0, 99.0)
}

/// JS `flags & bits`: both sides as 32-bit integers.
fn bits(flags: i64, mask: i64) -> i32 {
    (flags as i32) & (mask as i32)
}

/// Whether the manifest describes an app Steam is still installing or updating (see the header comment).
pub fn is_in_flight(acf: &AcfProgress) -> bool {
    if bits(acf.state_flags, STATE_FULLY_INSTALLED) == 0 {
        return true;
    }
    if bits(acf.state_flags, STATE_IN_FLIGHT_BITS) != 0 {
        return true;
    }
    if acf.build_id == 0 {
        return true;
    }
    acf.target_build_id > 0 && acf.target_build_id != acf.build_id
}

/// Map a manifest to a probe result; `install_dir_exists` is the scan's own "done" condition next to bit 4.
pub fn progress_from_acf(acf: &AcfProgress, install_dir_exists: bool) -> ProbeResult {
    let fingerprint = [
        acf.state_flags,
        acf.bytes_downloaded,
        acf.bytes_to_download,
        acf.bytes_staged,
        acf.bytes_to_stage,
        acf.build_id,
        acf.target_build_id,
        i64::from(install_dir_exists),
    ]
    .iter()
    .map(i64::to_string)
    .collect::<Vec<_>>()
    .join(":");
    if bits(acf.state_flags, STATE_UNINSTALLING) != 0 {
        return ProbeResult {
            cancelled: Some(true),
            fingerprint,
            ..Default::default()
        };
    }
    if !is_in_flight(acf) {
        return ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(100.0),
            complete: install_dir_exists.then_some(true),
            fingerprint,
            ..Default::default()
        };
    }
    // In flight: the confirming scan may already see bit 4 and the folder, but the watch is not done yet.
    let in_flight = Some(true);
    let paused = bits(acf.state_flags, STATE_UPDATE_PAUSED) != 0;
    let message = paused.then(|| t_main("mainInstalls.pausedInSteam", None));
    if acf.bytes_to_download > 0 {
        if acf.bytes_downloaded >= acf.bytes_to_download {
            // Download complete: staging / committing. Staged bytes give the second phase its own percent.
            if acf.bytes_to_stage > 0 {
                return ProbeResult {
                    state: Some(InstallState::Installing),
                    percent: Some(pct(acf.bytes_staged, acf.bytes_to_stage)),
                    bytes_done: Some(acf.bytes_staged),
                    bytes_total: Some(acf.bytes_to_stage),
                    message,
                    in_flight,
                    fingerprint,
                    ..Default::default()
                };
            }
            return ProbeResult {
                state: Some(InstallState::Installing),
                percent: Some(99.0),
                message,
                in_flight,
                fingerprint,
                ..Default::default()
            };
        }
        return ProbeResult {
            state: Some(if acf.bytes_downloaded == 0 {
                InstallState::Queued
            } else {
                InstallState::Downloading
            }),
            percent: Some(pct(acf.bytes_downloaded, acf.bytes_to_download)),
            bytes_done: Some(acf.bytes_downloaded),
            bytes_total: Some(acf.bytes_to_download),
            message,
            in_flight,
            fingerprint,
            ..Default::default()
        };
    }
    ProbeResult {
        state: Some(InstallState::Queued),
        message,
        in_flight,
        fingerprint,
        ..Default::default()
    }
}

/// TS `() => Promise<string[]>`.
pub type SteamLibraries = Arc<dyn Fn() -> BoxFuture<'static, Vec<PathBuf>> + Send + Sync>;

#[derive(Clone)]
pub struct SteamProbeDeps {
    pub app_id: i64,
    /// Library roots (the folders holding `steamapps`), re-read on every probe so a new library is picked up.
    pub libraries: SteamLibraries,
}

#[derive(Default)]
struct SteamProbeState {
    seen_manifest: bool,
    missing_probes: u32,
    last: Option<ProbeResult>,
}

pub fn create_steam_probe(deps: SteamProbeDeps) -> InstallProbe {
    let state = Arc::new(Mutex::new(SteamProbeState::default()));
    Arc::new(move || {
        let deps = deps.clone();
        let state = state.clone();
        async move {
            let mut state = state.lock().await;
            let app_id = deps.app_id.to_string();
            let libraries = (deps.libraries)().await;
            let mut downloading = false;
            let mut unreadable = false;
            for library in &libraries {
                let steamapps = library.join("steamapps");
                let file = steamapps.join(format!("appmanifest_{app_id}.acf"));
                if !downloading {
                    downloading = is_directory(steamapps.join("downloading").join(&app_id)).await;
                }
                let Some(text) = read_text_if_exists(&file).await else {
                    // Missing, or present but locked (Steam's `.acf.tmp` rename, the final commit): only a file
                    // that is not there is "missing".
                    if stat_safe(&file).await.is_some() {
                        unreadable = true;
                    }
                    continue;
                };
                let Some(acf) = parse_acf_progress(&text) else {
                    // Torn read while Steam rewrites the file: keep the previous result and look again next time.
                    unreadable = true;
                    continue;
                };
                state.seen_manifest = true;
                state.missing_probes = 0;
                let dir_exists = !acf.install_dir.is_empty()
                    && is_directory(steamapps.join("common").join(&acf.install_dir)).await;
                let result = progress_from_acf(&acf, dir_exists);
                state.last = Some(result.clone());
                return Some(result);
            }
            if unreadable {
                return state.last.clone();
            }
            if downloading {
                state.missing_probes = 0;
                let result = ProbeResult {
                    state: Some(InstallState::Downloading),
                    in_flight: Some(true),
                    fingerprint: format!(
                        "downloading-dir:{}",
                        downloading_size(&libraries, &app_id).await
                    ),
                    ..Default::default()
                };
                state.last = Some(result.clone());
                return Some(result);
            }
            if state.seen_manifest {
                state.missing_probes += 1;
                if state.missing_probes >= MISSING_PROBES_FOR_CANCEL {
                    return Some(ProbeResult {
                        cancelled: Some(true),
                        fingerprint: "gone".to_string(),
                        ..Default::default()
                    });
                }
                return state.last.clone();
            }
            None
        }
        .boxed()
    })
}

async fn downloading_size(libraries: &[PathBuf], app_id: &str) -> usize {
    let mut count = 0;
    for library in libraries {
        let dir = library.join("steamapps").join("downloading").join(app_id);
        count += list_dir(dir).await.len();
    }
    count
}
