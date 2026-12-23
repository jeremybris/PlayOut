//! Ubisoft Connect install progress (grade: state-only, docs/research/store-accounts.md §7.3): the
//! `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs\<id>` key names the install folder as soon as the download
//! starts; `uplay_install.state` with a first byte of 0x0A marks the install complete. Folder growth feeds the
//! indeterminate bar in between.

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::types::InstallState;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use super::probe_fs::{dir_size, DirSizeOptions};
use super::tracker::{InstallProbe, ProbeResult};
use crate::system::registry::{
    read_registry_key, ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryView,
};
use crate::util::fs::is_directory;
use crate::util::text::js_trim;

const INSTALLS_KEY: &str = "SOFTWARE\\Ubisoft\\Launcher\\Installs";
const STATE_INSTALLED: u8 = 0x0a;

pub fn install_dir_from_key(key: Option<&RegistryKey>) -> Option<String> {
    let value = key?.values.get("InstallDir")?;
    // `typeof value === 'string'`: read through the value's JSON form, whatever the registry module calls its
    // variants (a number, a list and null are no install folder).
    let value = serde_json::to_value(value).ok()?;
    let value = js_trim(value.as_str()?);
    if value.is_empty() {
        return None;
    }
    Some(value.replace('/', "\\").trim_end_matches('\\').to_string())
}

pub fn progress_from_state(bytes: i64, state_first_byte: Option<u8>) -> ProbeResult {
    if state_first_byte == Some(STATE_INSTALLED) {
        return ProbeResult {
            state: Some(InstallState::Installing),
            percent: Some(100.0),
            complete: Some(true),
            fingerprint: format!("installed:{bytes}"),
            ..Default::default()
        };
    }
    ProbeResult {
        state: Some(InstallState::Downloading),
        bytes_done: Some(bytes),
        fingerprint: format!(
            "bytes:{bytes}:{}",
            state_first_byte.map_or_else(|| "-".to_string(), |byte| byte.to_string())
        ),
        ..Default::default()
    }
}

pub async fn read_state_first_byte(file: impl AsRef<Path>) -> Option<u8> {
    let mut handle = tokio::fs::File::open(file.as_ref()).await.ok()?;
    let mut buffer = [0u8; 1];
    match handle.read(&mut buffer).await {
        Ok(1) => Some(buffer[0]),
        _ => None,
    }
}

/// TS `typeof readRegistryKey`.
pub type ReadRegistryKeyFn = Arc<
    dyn Fn(RegistryHive, String, ReadRegistryKeyOptions) -> BoxFuture<'static, Option<RegistryKey>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct UbisoftProbeDeps {
    pub id: String,
    pub read_key: Option<ReadRegistryKeyFn>,
}

#[derive(Default)]
struct UbisoftProbeState {
    cached_dir: Option<String>,
    seen: bool,
}

pub fn create_ubisoft_probe(deps: UbisoftProbeDeps) -> InstallProbe {
    let read_key: ReadRegistryKeyFn = deps.read_key.unwrap_or_else(|| {
        Arc::new(
            |hive: RegistryHive, path: String, options: ReadRegistryKeyOptions| {
                async move { read_registry_key(hive, &path, options).await }.boxed()
            },
        )
    });
    let id = deps.id;
    // The InstallDir never moves once the key exists: it is read (one or two PowerShell runs) until it appears and
    // cached from then on, so a 10 s probe costs a folder walk, not a registry read.
    let state = Arc::new(Mutex::new(UbisoftProbeState::default()));
    Arc::new(move || {
        let read_key = read_key.clone();
        let id = id.clone();
        let state = state.clone();
        async move {
            let mut state = state.lock().await;
            if state.cached_dir.is_none() {
                let path = format!("{INSTALLS_KEY}\\{id}");
                let mut key = read_key(
                    RegistryHive::Hklm,
                    path.clone(),
                    ReadRegistryKeyOptions {
                        view: Some(RegistryView::X86),
                        depth: Some(0),
                        ..Default::default()
                    },
                )
                .await;
                if key.is_none() {
                    key = read_key(
                        RegistryHive::Hklm,
                        path,
                        ReadRegistryKeyOptions {
                            view: Some(RegistryView::Default),
                            depth: Some(0),
                            ..Default::default()
                        },
                    )
                    .await;
                }
                state.cached_dir = install_dir_from_key(key.as_ref());
            }
            let dir = match state.cached_dir.clone() {
                Some(dir) if is_directory(&dir).await => dir,
                _ => {
                    // The folder vanished after it existed: cancelled; the key itself is re-read next time.
                    if state.seen {
                        state.cached_dir = None;
                    }
                    return state.seen.then(|| ProbeResult {
                        cancelled: Some(true),
                        fingerprint: "gone".to_string(),
                        ..Default::default()
                    });
                }
            };
            state.seen = true;
            let bytes = dir_size(&dir, DirSizeOptions::default()).await;
            let first = read_state_first_byte(Path::new(&dir).join("uplay_install.state")).await;
            Some(progress_from_state(bytes, first))
        }
        .boxed()
    })
}
