//! Epic install progress (grade: state-only with a measured fallback, docs/research/store-accounts.md §2.4): the
//! `.item` manifest for the AppName appears when the install starts with `bIsIncompleteInstall: true`; the percent
//! is the install folder's size (without .egstore) against `InstallSize`. The manifest flipping to complete with the
//! launch executable in place means done; a manifest that disappears again means cancelled.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::InstallState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use super::probe_fs::{dir_size, DirSizeOptions};
use super::tracker::{InstallProbe, ProbeResult};
use crate::util::fs::{is_file, list_dir, read_json};
use crate::util::paths::lexical_normalize;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EpicItemManifest {
    #[serde(rename = "AppName", default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(
        rename = "InstallLocation",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub install_location: Option<String>,
    #[serde(
        rename = "InstallSize",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub install_size: Option<f64>,
    #[serde(
        rename = "LaunchExecutable",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub launch_executable: Option<String>,
    #[serde(
        rename = "bIsIncompleteInstall",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub b_is_incomplete_install: Option<bool>,
}

impl EpicItemManifest {
    /// The fields this reader looks at, out of whatever JSON the file holds: a field of another type than expected
    /// counts as absent instead of making the whole file unreadable (TS read the file untyped).
    pub fn from_value(value: &Value) -> Option<EpicItemManifest> {
        let object = value.as_object()?;
        let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
        // `bIsIncompleteInstall ? 1 : 0` and `=== false`: only a real `false` is "complete"; any other falsy value
        // is neither.
        let incomplete = match object.get("bIsIncompleteInstall") {
            Some(Value::Bool(flag)) => Some(*flag),
            Some(Value::Number(number)) => number
                .as_f64()
                .is_some_and(|n| n != 0.0 && !n.is_nan())
                .then_some(true),
            Some(Value::String(text)) => (!text.is_empty()).then_some(true),
            Some(Value::Array(_)) | Some(Value::Object(_)) => Some(true),
            Some(Value::Null) | None => None,
        };
        Some(EpicItemManifest {
            app_name: text("AppName"),
            install_location: text("InstallLocation"),
            install_size: object.get("InstallSize").and_then(Value::as_f64),
            launch_executable: text("LaunchExecutable"),
            b_is_incomplete_install: incomplete,
        })
    }
}

/// Map a manifest and the bytes present on disk to a probe result.
pub fn progress_from_item(
    item: &EpicItemManifest,
    bytes_on_disk: i64,
    launch_exe_exists: bool,
) -> ProbeResult {
    let total = item.install_size.filter(|size| *size > 0.0);
    let fingerprint = format!(
        "{}:{}:{}",
        if item.b_is_incomplete_install == Some(true) {
            1
        } else {
            0
        },
        bytes_on_disk,
        if launch_exe_exists { 1 } else { 0 }
    );
    if item.b_is_incomplete_install == Some(false) {
        return if launch_exe_exists {
            ProbeResult {
                state: Some(InstallState::Installing),
                percent: Some(100.0),
                complete: Some(true),
                fingerprint,
                ..Default::default()
            }
        } else {
            ProbeResult {
                state: Some(InstallState::Installing),
                fingerprint,
                ..Default::default()
            }
        };
    }
    if let Some(total) = total {
        return ProbeResult {
            state: Some(InstallState::Downloading),
            percent: Some((bytes_on_disk as f64 / total * 100.0).min(99.0).max(0.0)),
            bytes_done: Some(bytes_on_disk),
            bytes_total: Some(total as i64),
            fingerprint,
            ..Default::default()
        };
    }
    ProbeResult {
        state: Some(InstallState::Downloading),
        bytes_done: Some(bytes_on_disk),
        fingerprint,
        ..Default::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpicProbeDeps {
    pub app_name: String,
    pub manifests_dir: PathBuf,
}

struct EpicProbeState {
    known_file: Option<PathBuf>,
    seen: bool,
}

/// Node's `path.join(dir, name)`: always below `dir`, where `Path::join` would let a `name` that starts with a
/// separator ("/Game.exe") leave it.
fn join(dir: &str, name: &str) -> PathBuf {
    lexical_normalize(format!("{dir}{}{name}", std::path::MAIN_SEPARATOR))
}

/// The manifest in `file` when it is the wanted app's (`wanted`: lower case).
async fn read_item(file: &Path, wanted: &str) -> Option<EpicItemManifest> {
    let value = read_json::<Value>(file).await?;
    let item = EpicItemManifest::from_value(&value)?;
    (item.app_name.as_deref().unwrap_or("").to_lowercase() == wanted).then_some(item)
}

async fn find_item(
    state: &mut EpicProbeState,
    manifests_dir: &Path,
    wanted: &str,
) -> Option<EpicItemManifest> {
    if let Some(known) = state.known_file.clone() {
        if let Some(item) = read_item(&known, wanted).await {
            return Some(item);
        }
        state.known_file = None;
    }
    for entry in list_dir(manifests_dir).await {
        if !entry.is_file() || !entry.name.to_lowercase().ends_with(".item") {
            continue;
        }
        let file = manifests_dir.join(&entry.name);
        if let Some(item) = read_item(&file, wanted).await {
            state.known_file = Some(file);
            return Some(item);
        }
    }
    None
}

pub fn create_epic_probe(deps: EpicProbeDeps) -> InstallProbe {
    let wanted: Arc<str> = Arc::from(deps.app_name.to_lowercase().as_str());
    let manifests_dir: Arc<Path> = Arc::from(deps.manifests_dir.as_path());
    let state = Arc::new(Mutex::new(EpicProbeState {
        known_file: None,
        seen: false,
    }));
    Arc::new(move || {
        let wanted = wanted.clone();
        let manifests_dir = manifests_dir.clone();
        let state = state.clone();
        async move {
            let mut state = state.lock().await;
            let Some(item) = find_item(&mut state, &manifests_dir, &wanted).await else {
                return state.seen.then(|| ProbeResult {
                    cancelled: Some(true),
                    fingerprint: "gone".to_string(),
                    ..Default::default()
                });
            };
            state.seen = true;
            let location = item
                .install_location
                .as_deref()
                .map(str::trim)
                .filter(|location| !location.is_empty());
            let bytes = match location {
                Some(location) => {
                    dir_size(
                        location,
                        DirSizeOptions {
                            exclude: Some(vec![".egstore".to_string()]),
                            ..Default::default()
                        },
                    )
                    .await
                }
                None => 0,
            };
            let exe = match (location, item.launch_executable.as_deref()) {
                (Some(location), Some(launch)) if !launch.is_empty() => {
                    Some(join(location, launch))
                }
                _ => None,
            };
            let exe_exists = match exe {
                Some(exe) => is_file(&exe).await,
                None => false,
            };
            Some(progress_from_item(&item, bytes, exe_exists))
        }
        .boxed()
    })
}
