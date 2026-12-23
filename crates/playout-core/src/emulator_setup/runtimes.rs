// The runtimes a clean Windows lacks and some emulators need: the Visual C++ 2015-2022 x64 runtime and the DirectX 9
// June 2010 runtime. Checked in the registry / SysWOW64, installed elevated.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use playout_shared::translate_vars;
use tokio_util::sync::CancellationToken;

use super::download::{download_file, Fetch, HttpDeps};
use super::run::is_js_space;
use super::types::{ResolvedDownload, RuntimeId};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::system::powershell::ps_quote;
use crate::system::registry::RegistryHive;
use crate::util::real_fs::{rm, RmOptions};

/// `readRegistry(hive, key, valueName)`: one registry value as a string, None when the key or value is missing.
pub type ReadRegistry = Arc<
    dyn Fn(RegistryHive, &str, &str) -> BoxFuture<'static, anyhow::Result<Option<String>>>
        + Send
        + Sync,
>;
/// `exists(path)`.
pub type PathExists = Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<bool>> + Send + Sync>;
/// `runElevated(file, args)`: the exit code (1223 = UAC declined).
pub type RunElevated =
    Arc<dyn Fn(&str, &[String]) -> BoxFuture<'static, Option<i32>> + Send + Sync>;
/// `onBytes(done, total)`.
pub type OnRuntimeBytes = Arc<dyn Fn(u64, u64) + Send + Sync>;
/// `downloadFile(d, dir, deps, onBytes)` as a seam (see [`RuntimeDeps::download_file`]).
pub type DownloadFileFn = Arc<
    dyn Fn(
            ResolvedDownload,
            PathBuf,
            HttpDeps,
            Option<OnRuntimeBytes>,
        ) -> BoxFuture<'static, anyhow::Result<PathBuf>>
        + Send
        + Sync,
>;
/// `typeof runtimesMissing`, for the service's injectable modules.
pub type RuntimesMissingFn =
    Arc<dyn Fn(Vec<RuntimeId>, RuntimeDeps) -> BoxFuture<'static, Vec<RuntimeId>> + Send + Sync>;
/// `typeof ensureRuntimes`, for the service's injectable modules.
pub type EnsureRuntimesFn =
    Arc<dyn Fn(Vec<RuntimeId>, RuntimeDeps) -> BoxFuture<'static, Vec<String>> + Send + Sync>;

/// What the runtime checks and installs need (injectable for tests).
///
/// PORT-NOTE: TS `RuntimeDeps extends HttpDeps`; the four HttpDeps fields are repeated here ([`RuntimeDeps::http`]
/// gives them back as one HttpDeps).
#[derive(Clone)]
pub struct RuntimeDeps {
    /// HttpDeps: default `reqwest`.
    pub fetch: Option<Fetch>,
    /// HttpDeps: cancels lookups and downloads.
    pub signal: Option<CancellationToken>,
    /// HttpDeps.
    pub log: Logger,
    /// HttpDeps: base delay between attempts (default 1000 ms).
    pub retry_delay_ms: Option<u64>,
    /// Where installers are downloaded (and DirectX extracted); they are deleted afterwards.
    pub work_dir: PathBuf,
    /// One registry value as a string ('1', '0x1', '14'), or None when the key or value is missing. In the app:
    /// `registry_value(hive, key, name, None)` from system/registry.rs.
    pub read_registry: ReadRegistry,
    pub exists: PathExists,
    /// Run a program elevated and return its exit code (1223 = UAC declined); see run.rs run_elevated.
    pub run_elevated: RunElevated,
    pub on_bytes: Option<OnRuntimeBytes>,
    /// %WINDIR% (tests); defaults to %SystemRoot% or C:\Windows.
    pub windows_dir: Option<PathBuf>,
    /// PORT-NOTE: not in the TypeScript, whose tests replaced the `./download` module (`vi.mock`); this is that
    /// seam. None: the real [`download_file`].
    pub download_file: Option<DownloadFileFn>,
}

impl RuntimeDeps {
    /// The HttpDeps part.
    pub fn http(&self) -> HttpDeps {
        HttpDeps {
            fetch: self.fetch.clone(),
            signal: self.signal.clone(),
            log: self.log.clone(),
            retry_delay_ms: self.retry_delay_ms,
        }
    }
}

const VC_KEYS: [&str; 2] = [
    "SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64",
    "SOFTWARE\\WOW6432Node\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64",
];

pub static VCREDIST_DOWNLOAD: LazyLock<ResolvedDownload> = LazyLock::new(|| ResolvedDownload {
    version: "14".to_string(),
    url: "https://aka.ms/vs/17/release/vc_redist.x64.exe".to_string(),
    file_name: "vc_redist.x64.exe".to_string(),
    sha256: None,
    size: None,
});

pub static DIRECTX_DOWNLOAD: LazyLock<ResolvedDownload> = LazyLock::new(|| {
    ResolvedDownload {
    version: "Jun2010".to_string(),
    url: "https://download.microsoft.com/download/8/4/A/84A35BF1-DAFE-4AE8-82AF-AD2AE20B6B14/directx_Jun2010_redist.exe"
        .to_string(),
    file_name: "directx_Jun2010_redist.exe".to_string(),
    sha256: None,
    size: Some(100275120),
}
});

/// vc_redist exit codes that mean installed: success, a newer version already present, reboot required.
const VC_OK: [i32; 3] = [0, 1638, 3010];
const DECLINED: i32 = 1223;

/// The id as TypeScript spelled it (for the log).
fn id_text(id: &RuntimeId) -> &'static str {
    match id {
        RuntimeId::Vcredist => "vcredist",
        RuntimeId::Directx9 => "directx9",
    }
}

/// JavaScript's `String.prototype.trim`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// Parse a registry number given as decimal ('14') or hex ('0x1'); None when it is neither.
///
/// PORT-NOTE: the result is a float as in JavaScript, so a number too long for an integer still reads as a number
/// (`parseInt` never overflowed).
pub fn parse_registry_number(value: Option<&str>) -> Option<f64> {
    let text = js_trim(value?);
    let bytes = text.as_bytes();
    if bytes.len() > 2
        && bytes[0] == b'0'
        && (bytes[1] == b'x' || bytes[1] == b'X')
        && bytes[2..].iter().all(u8::is_ascii_hexdigit)
    {
        return Some(text[2..].chars().fold(0f64, |n, ch| {
            n * 16.0 + f64::from(ch.to_digit(16).unwrap_or(0))
        }));
    }
    if !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit) {
        return Some(text.chars().fold(0f64, |n, ch| {
            n * 10.0 + f64::from(ch.to_digit(10).unwrap_or(0))
        }));
    }
    None
}

async fn vcredist_installed(deps: &RuntimeDeps) -> bool {
    for key in VC_KEYS {
        let read = |name: &'static str| {
            let pending = (deps.read_registry)(RegistryHive::Hklm, key, name);
            // A lookup that fails reads as a missing value.
            async move { parse_registry_number(pending.await.ok().flatten().as_deref()) }
        };
        let (installed, major, minor) =
            futures::join!(read("Installed"), read("Major"), read("Minor"));
        if let (Some(installed), Some(major), Some(minor)) = (installed, major, minor) {
            if installed == 1.0 && major >= 14.0 && minor >= 40.0 {
                return true;
            }
        }
    }
    false
}

async fn directx9_installed(deps: &RuntimeDeps) -> bool {
    let windows = deps
        .windows_dir
        .clone()
        .or_else(|| std::env::var_os("SystemRoot").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    let dir = windows.join("SysWOW64");
    for dll in ["d3dx9_42.dll", "xinput1_3.dll"] {
        if !(deps.exists)(&dir.join(dll)).await.unwrap_or(false) {
            return false;
        }
    }
    true
}

async fn installed(id: &RuntimeId, deps: &RuntimeDeps) -> bool {
    match id {
        RuntimeId::Vcredist => vcredist_installed(deps).await,
        RuntimeId::Directx9 => directx9_installed(deps).await,
    }
}

/// The runtimes of `needs` that this PC lacks (deduplicated, in the order given).
pub async fn runtimes_missing(needs: &[RuntimeId], deps: &RuntimeDeps) -> Vec<RuntimeId> {
    let mut unique: Vec<RuntimeId> = Vec::new();
    for id in needs {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    let mut missing: Vec<RuntimeId> = Vec::new();
    for id in unique {
        if !installed(&id, deps).await {
            missing.push(id);
        }
    }
    missing
}

/// Install the runtimes of `needs` this PC lacks: the Visual C++ 2015-2022 x64 runtime and the DirectX 9 June 2010
/// runtime, each with one UAC prompt. Never fails; returns short user-facing notices (declined prompt, failed or
/// still-missing install).
pub async fn ensure_runtimes(needs: &[RuntimeId], deps: &RuntimeDeps) -> Vec<String> {
    let mut notices: Vec<String> = Vec::new();
    for id in runtimes_missing(needs, deps).await {
        let is_vc = matches!(id, RuntimeId::Vcredist);
        let result = if is_vc {
            install_vcredist(deps).await
        } else {
            install_directx(deps).await
        };
        match result {
            Ok(Some(notice)) => notices.push(notice),
            Ok(None) => {
                if !installed(&id, deps).await {
                    notices.push(if is_vc {
                        t_main("mainEmulatorSetup.runtimes.vcStillMissing", None)
                    } else {
                        t_main("mainEmulatorSetup.runtimes.dxStillMissing", None)
                    });
                }
            }
            Err(err) => {
                let error = err.to_string();
                deps.log
                    .warn(format!("runtime {} failed: {error}", id_text(&id)));
                let vars = translate_vars! { "error" => error };
                notices.push(if is_vc {
                    t_main("mainEmulatorSetup.runtimes.vcInstallError", Some(&vars))
                } else {
                    t_main("mainEmulatorSetup.runtimes.dxInstallError", Some(&vars))
                });
            }
        }
    }
    notices
}

/// `downloadFile(d, deps.workDir, deps, deps.onBytes)`.
async fn download(d: &ResolvedDownload, deps: &RuntimeDeps) -> anyhow::Result<PathBuf> {
    let http = deps.http();
    match &deps.download_file {
        Some(seam) => {
            seam(
                d.clone(),
                deps.work_dir.clone(),
                http,
                deps.on_bytes.clone(),
            )
            .await
        }
        None => {
            let on_bytes = deps.on_bytes.clone();
            download_file(
                d,
                &deps.work_dir,
                &http,
                on_bytes
                    .as_ref()
                    .map(|f| &**f as &(dyn Fn(u64, u64) + Send + Sync)),
            )
            .await
        }
    }
}

/// `String(code ?? 'none')`, with the code unsigned as Node reads it (2147944002, not -2147023294).
fn code_text(code: Option<i32>) -> String {
    code.map_or_else(|| "none".to_string(), |c| (c as u32).to_string())
}

/// JavaScript's template `${code}` (`null` for none).
fn code_log(code: Option<i32>) -> String {
    code.map_or_else(|| "null".to_string(), |c| (c as u32).to_string())
}

const RM_FILE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};
const RM_TREE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

async fn install_vcredist(deps: &RuntimeDeps) -> anyhow::Result<Option<String>> {
    tokio::fs::create_dir_all(&deps.work_dir).await?;
    let file = download(&VCREDIST_DOWNLOAD, deps).await?;
    let notice = async {
        let code = (deps.run_elevated)(
            &file.to_string_lossy(),
            &[
                "/install".to_string(),
                "/passive".to_string(),
                "/norestart".to_string(),
            ],
        )
        .await;
        deps.log
            .info(format!("vc_redist exited with {}", code_log(code)));
        if code.is_some_and(|c| VC_OK.contains(&c)) {
            return None;
        }
        if code == Some(DECLINED) {
            return Some(t_main("mainEmulatorSetup.runtimes.vcDeclined", None));
        }
        Some(t_main(
            "mainEmulatorSetup.runtimes.vcFailed",
            Some(&translate_vars! { "code" => code_text(code) }),
        ))
    }
    .await;
    // `finally`
    let _ = rm(&file, RM_FILE).await;
    Ok(notice)
}

/// The PowerShell script that extracts the DirectX redist and runs DXSETUP silently (one elevation for both).
pub fn directx_script(redist: impl AsRef<Path>, extract_dir: impl AsRef<Path>) -> String {
    let redist = redist.as_ref().to_string_lossy();
    let setup = extract_dir.as_ref().join("DXSETUP.exe");
    let extract_dir = extract_dir.as_ref().to_string_lossy();
    let target = if extract_dir.chars().any(is_js_space) {
        format!("/T:\"{extract_dir}\"")
    } else {
        format!("/T:{extract_dir}")
    };
    [
        "$ErrorActionPreference = 'Stop'".to_string(),
        format!(
            "$x = Start-Process -FilePath {} -ArgumentList {} -Wait -PassThru",
            ps_quote(&redist),
            ps_quote(&format!("/Q {target}"))
        ),
        "if ($x.ExitCode -ne 0) { exit $x.ExitCode }".to_string(),
        format!(
            "$s = Start-Process -FilePath {} -ArgumentList '/silent' -Wait -PassThru",
            ps_quote(&setup.to_string_lossy())
        ),
        "exit $s.ExitCode".to_string(),
        String::new(),
    ]
    .join("\r\n")
}

async fn install_directx(deps: &RuntimeDeps) -> anyhow::Result<Option<String>> {
    tokio::fs::create_dir_all(&deps.work_dir).await?;
    let extract_dir = deps.work_dir.join("directx");
    let script = deps.work_dir.join("install-directx.ps1");
    let file = download(&DIRECTX_DOWNLOAD, deps).await?;
    let result: anyhow::Result<Option<String>> = async {
        let size = tokio::fs::metadata(&file).await?.len();
        if Some(size) != DIRECTX_DOWNLOAD.size {
            return Ok(Some(t_main(
                "mainEmulatorSetup.runtimes.dxIncomplete",
                Some(&translate_vars! {
                    "size" => size.to_string(),
                    "expected" => DIRECTX_DOWNLOAD.size.unwrap_or(0).to_string(),
                }),
            )));
        }
        rm(&extract_dir, RM_TREE).await?;
        tokio::fs::create_dir_all(&extract_dir).await?;
        // UTF-8 with a BOM: Windows PowerShell 5.1 reads a BOM-less script in the ANSI code page.
        tokio::fs::write(
            &script,
            format!("\u{feff}{}", directx_script(&file, &extract_dir)),
        )
        .await?;
        let code = (deps.run_elevated)(
            "powershell.exe",
            &[
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                script.to_string_lossy().into_owned(),
            ],
        )
        .await;
        deps.log
            .info(format!("DirectX setup exited with {}", code_log(code)));
        if code == Some(0) {
            return Ok(None);
        }
        if code == Some(DECLINED) {
            return Ok(Some(t_main("mainEmulatorSetup.runtimes.dxDeclined", None)));
        }
        Ok(Some(t_main(
            "mainEmulatorSetup.runtimes.dxFailed",
            Some(&translate_vars! { "code" => code_text(code) }),
        )))
    }
    .await;
    // `finally`
    let _ = rm(&file, RM_FILE).await;
    let _ = rm(&script, RM_FILE).await;
    let _ = rm(&extract_dir, RM_TREE).await;
    result
}
