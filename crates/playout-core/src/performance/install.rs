// Installing and removing the elevated power helper (docs/home-overlay.md, Power profiles). One UAC prompt installs
// PawnIO when it is missing (its official signed installer), the signed PawnIO module for this CPU, helper.ps1, the
// user's SID (user.sid: whose pipe the helper serves), the pinned PresentMon build (Dynamic TDP's frame rates,
// presentmon.rs), and a scheduled task that runs helper.ps1 as SYSTEM from boot (restarted if it fails) and is
// started at once, so PlayOut only ever connects to its pipe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use futures::future::BoxFuture;
use regex::Regex;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use super::helper::script::{
    helper_script, install_exit_text, install_script, remove_script, sha256, InstallScriptFile,
    InstallScriptModules, InstallScriptOptions, HELPER_USER_FILE, INSTALL_EXIT,
};
use super::presentmon::{PRESENTMON_DOWNLOAD, PRESENTMON_FILE};
use crate::emulator_setup::download::{download_file, fetch_json, HttpDeps};
use crate::emulator_setup::run::{encoded_power_shell_args, run_elevated, RunElevatedOptions};
use crate::emulator_setup::types::ResolvedDownload;
use crate::home_button::io::win32_join;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::system::power::{exec_command, CommandRunner};
use crate::system::ps_worker::{PsRunOptions, PsRunner};

/// PawnIO's installer releases (pawnio.eu links here; namazso/PawnIO itself publishes no release assets).
pub const PAWNIO_SETUP_API: &str =
    "https://api.github.com/repos/namazso/PawnIO.Setup/releases/latest";
pub const PAWNIO_MODULES_API: &str =
    "https://api.github.com/repos/namazso/PawnIO.Modules/releases/latest";

const PAWNIO_UNINSTALL_KEY: &str =
    "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\PawnIO";

/// The PawnIO module the helper loads: 'IntelMSR.bin' or 'RyzenSMU.bin'.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HelperModule {
    #[serde(rename = "IntelMSR.bin")]
    IntelMsr,
    #[serde(rename = "RyzenSMU.bin")]
    RyzenSmu,
}

impl HelperModule {
    pub fn as_str(&self) -> &'static str {
        match self {
            HelperModule::IntelMsr => "IntelMSR.bin",
            HelperModule::RyzenSmu => "RyzenSMU.bin",
        }
    }
}

impl std::fmt::Display for HelperModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for HelperModule {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "IntelMSR.bin" => Ok(HelperModule::IntelMsr),
            "RyzenSMU.bin" => Ok(HelperModule::RyzenSmu),
            other => Err(anyhow::anyhow!("unknown HelperModule: {other}")),
        }
    }
}

/// What JavaScript's `String.prototype.trim` removes (white space and line terminators).
fn is_js_white_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_white_space)
}

static LOCAL_DRIVE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z]:\\").expect("a valid pattern"));

/// The helper folder, ProgramData\PlayOut\PowerHelper, with ProgramData from the known folder
/// ([Environment]::GetFolderPath('CommonApplicationData'), through the PowerShell worker): the same resolution the
/// elevated scripts make themselves. Never %ProgramData% from PlayOut's environment, which a user-level process can
/// override. PlayOut only reads the install state from this path; it never passes it to the elevated scripts.
pub async fn resolve_helper_dir(ps: &dyn PsRunner) -> anyhow::Result<String> {
    let base = ps
        .run(
            "[Environment]::GetFolderPath('CommonApplicationData')",
            Some(PsRunOptions {
                timeout_ms: Some(10_000),
            }),
        )
        .await?;
    let dir = match &base {
        Value::String(text) => js_trim(text),
        _ => "",
    };
    // A path that starts with a drive letter, a colon and a backslash is absolute (`win32.isAbsolute`) as well.
    if !LOCAL_DRIVE_PATH.is_match(dir) {
        return Err(anyhow::anyhow!(t_main(
            "mainPerformance.install.noProgramData",
            None
        )));
    }
    Ok(win32_join(&[dir, "PlayOut", "PowerHelper"]))
}

static SHA256_DIGEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sha256:[0-9a-f]{64}$").expect("a valid pattern"));

/// The asset of a GitHub "latest release" answer whose name matches, as a download (digest = SHA-256 when given).
pub fn pick_asset(release: &Value, name: &Regex) -> Option<ResolvedDownload> {
    let assets: &[Value] = match release.get("assets") {
        Some(Value::Array(assets)) => assets,
        _ => &[],
    };
    let a = assets.iter().find(|x| match x.get("name") {
        Some(Value::String(asset_name)) => name.is_match(asset_name),
        _ => false,
    })?;
    let (Some(Value::String(url)), Some(Value::String(file_name))) =
        (a.get("browser_download_url"), a.get("name"))
    else {
        return None;
    };
    if !url.starts_with("https://github.com/namazso/") {
        return None;
    }
    let digest = match a.get("digest") {
        Some(Value::String(digest)) if SHA256_DIGEST.is_match(digest) => {
            Some(digest[7..].to_lowercase())
        }
        _ => None,
    };
    Some(ResolvedDownload {
        version: match release.get("tag_name") {
            Some(Value::String(tag)) => tag.clone(),
            _ => "latest".to_string(),
        },
        url: url.clone(),
        file_name: file_name.clone(),
        sha256: digest,
        // PORT-NOTE: a size is a whole number of bytes here; a negative or fractional one (never sent) is cut.
        size: match a.get("size") {
            Some(Value::Number(n)) => n.as_u64().or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            }),
            _ => None,
        },
    })
}

// JS: /InstallLocation\s+REG_\w+\s+(.+)/i (`\w` is ASCII only, `.` stops at a line terminator).
static INSTALL_LOCATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)InstallLocation\s+REG_[0-9A-Za-z_]+\s+([^\n\r\u{2028}\u{2029}]+)")
        .expect("a valid pattern")
});

/// `reg query` output -> InstallLocation, or None.
pub fn parse_install_location(stdout: &str) -> Option<String> {
    let m = INSTALL_LOCATION.captures(stdout)?;
    let location = js_trim(m.get(1)?.as_str());
    if location.is_empty() {
        None
    } else {
        Some(location.to_string())
    }
}

/// PawnIO's folder when it is installed (its uninstall key, else Program Files\PawnIO), with PawnIOLib.dll in it.
/// `run` defaults to exec_command; `env` (tests: where Program Files is) to the process environment.
pub async fn find_pawn_io(
    run: Option<&CommandRunner>,
    env: Option<&HashMap<String, String>>,
) -> Option<PathBuf> {
    let args = [
        "query".to_string(),
        PAWNIO_UNINSTALL_KEY.to_string(),
        "/v".to_string(),
        "InstallLocation".to_string(),
    ];
    let r = match run {
        Some(run) => run("reg.exe", &args, 10_000).await,
        None => exec_command("reg.exe", &args, 10_000).await,
    };
    let program_files = match env {
        Some(env) => env.get("ProgramFiles").cloned(),
        None => std::env::var("ProgramFiles").ok(),
    }
    .filter(|folder| !folder.is_empty())
    .unwrap_or_else(|| "C:\\Program Files".to_string());
    let candidates: [Option<PathBuf>; 2] = [
        if r.code == 0 {
            parse_install_location(&r.stdout).map(PathBuf::from)
        } else {
            None
        },
        Some(PathBuf::from(program_files).join("PawnIO")),
    ];
    for dir in candidates.into_iter().flatten() {
        if tokio::fs::metadata(dir.join("PawnIOLib.dll")).await.is_ok() {
            return Some(dir);
        }
    }
    None
}

static HELPER_TEXT: OnceLock<String> = OnceLock::new();

/// The helper.ps1 this PlayOut version installs (generated once).
pub fn current_helper_script() -> &'static str {
    HELPER_TEXT.get_or_init(helper_script)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HelperInstallState {
    #[serde(rename = "missing")]
    Missing,
    #[serde(rename = "outdated")]
    Outdated,
    #[serde(rename = "installed")]
    Installed,
}

impl HelperInstallState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HelperInstallState::Missing => "missing",
            HelperInstallState::Outdated => "outdated",
            HelperInstallState::Installed => "installed",
        }
    }
}

impl std::fmt::Display for HelperInstallState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for HelperInstallState {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "missing" => Ok(HelperInstallState::Missing),
            "outdated" => Ok(HelperInstallState::Outdated),
            "installed" => Ok(HelperInstallState::Installed),
            other => Err(anyhow::anyhow!("unknown HelperInstallState: {other}")),
        }
    }
}

/// `fsp.readFile(path, 'utf8')`: invalid UTF-8 becomes U+FFFD, it never fails for it.
async fn read_text(path: &Path) -> std::io::Result<String> {
    let bytes = tokio::fs::read(path).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads the installed helper.ps1 (users may read the folder) and compares it with this version's. With `user_sid`,
/// a helper installed for another Windows user (user.sid) is 'outdated': its pipe is not this user's.
pub async fn helper_install_state(
    helper_dir: impl AsRef<Path>,
    module: HelperModule,
    user_sid: Option<&str>,
) -> HelperInstallState {
    let helper_dir = helper_dir.as_ref();
    let Ok(text) = read_text(&helper_dir.join("helper.ps1")).await else {
        return HelperInstallState::Missing;
    };
    if tokio::fs::metadata(helper_dir.join(module.as_str()))
        .await
        .is_err()
    {
        return HelperInstallState::Missing;
    }
    let Ok(owner) = read_text(&helper_dir.join(HELPER_USER_FILE)).await else {
        return HelperInstallState::Missing;
    };
    let owner = js_trim(&owner);
    if let Some(user_sid) = user_sid {
        if owner.to_uppercase() != user_sid.to_uppercase() {
            return HelperInstallState::Outdated;
        }
    }
    // An install from before Dynamic TDP (protocol 1) has no PresentMon.exe: an update brings it, not a fresh
    // install.
    if tokio::fs::metadata(helper_dir.join(PRESENTMON_FILE))
        .await
        .is_err()
    {
        return HelperInstallState::Outdated;
    }
    if sha256(&text) == sha256(current_helper_script()) {
        HelperInstallState::Installed
    } else {
        HelperInstallState::Outdated
    }
}

/// `(file, args) => Promise<number | null>`: runs a program elevated and answers its exit code (None when it could
/// not run or did not finish).
pub type RunElevatedFn =
    Arc<dyn Fn(&str, &[String]) -> BoxFuture<'static, Option<i32>> + Send + Sync>;

#[derive(Clone)]
pub struct InstallDeps {
    pub http: HttpDeps,
    /// Where downloads and the generated helper.ps1 wait for the elevated step.
    pub cache_dir: PathBuf,
    /// The user the helper's pipe is for (stored in the admin-only folder by the elevated step).
    pub user_sid: String,
    pub run: Option<CommandRunner>,
    /// Tests: where Program Files is.
    pub env: Option<HashMap<String, String>>,
    pub run_elevated: Option<RunElevatedFn>,
    /// Tests: another PresentMon download than the pinned one.
    pub presentmon: Option<ResolvedDownload>,
}

/// `{ ok: true } | { ok: false; cancelled: boolean; message: string }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallResult {
    Ok,
    Failed { cancelled: bool, message: String },
}

impl InstallResult {
    /// The TS `result.ok`.
    pub fn ok(&self) -> bool {
        matches!(self, InstallResult::Ok)
    }
}

impl Serialize for InstallResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            InstallResult::Ok => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("ok", &true)?;
                map.end()
            }
            InstallResult::Failed { cancelled, message } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("cancelled", cancelled)?;
                map.serialize_entry("message", message)?;
                map.end()
            }
        }
    }
}

async fn file_sha256(path: &Path) -> anyhow::Result<String> {
    Ok(sha256(tokio::fs::read(path).await?))
}

/// A cached download whose hash still matches is reused (a reinstall after a PlayOut update needs no download).
async fn cached_download(
    d: &ResolvedDownload,
    dir: &Path,
    http: &HttpDeps,
) -> anyhow::Result<PathBuf> {
    let path = dir.join(&d.file_name);
    if let Some(expected) = d.sha256.as_deref().filter(|hash| !hash.is_empty()) {
        // An unreadable file is simply not cached.
        if let Ok(actual) = file_sha256(&path).await {
            if actual == expected {
                return Ok(path);
            }
        }
    }
    download_file(d, dir, http, None).await
}

/// `version.replace(/[^\w.-]/g, '_')`: a version as a folder name.
fn version_folder(version: &str) -> String {
    version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The elevated step: the caller's, or run_elevated without a window.
async fn elevate(run_elevated: Option<&RunElevatedFn>, file: &str, args: &[String]) -> Option<i32> {
    match run_elevated {
        Some(run) => run(file, args).await,
        None => run_elevated_hidden(file, args).await,
    }
}

async fn run_elevated_hidden(file: &str, args: &[String]) -> Option<i32> {
    run_elevated(file, args, None, RunElevatedOptions { hidden: Some(true) }).await
}

async fn install_steps(deps: &InstallDeps, module: HelperModule) -> anyhow::Result<InstallResult> {
    tokio::fs::create_dir_all(&deps.cache_dir).await?;
    let helper_path = deps.cache_dir.join("helper.ps1");
    let text = current_helper_script();
    tokio::fs::write(&helper_path, text).await?;

    static MODULES_ZIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^release_[0-9A-Za-z_.]+\.zip$").expect("a valid pattern")
    });
    static SETUP_EXE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^PawnIO_setup\.exe$").expect("a valid pattern"));

    let release: Value = fetch_json(PAWNIO_MODULES_API, &deps.http, None).await?;
    let Some(modules) = pick_asset(&release, &MODULES_ZIP) else {
        return Err(anyhow::anyhow!(t_main(
            "mainPerformance.install.noModulesZip",
            None
        )));
    };
    let modules_path = cached_download(
        &modules,
        &deps
            .cache_dir
            .join("modules")
            .join(version_folder(&modules.version)),
        &deps.http,
    )
    .await?;

    let mut setup: Option<InstallScriptFile> = None;
    if find_pawn_io(deps.run.as_ref(), deps.env.as_ref())
        .await
        .is_none()
    {
        let release: Value = fetch_json(PAWNIO_SETUP_API, &deps.http, None).await?;
        let Some(d) = pick_asset(&release, &SETUP_EXE) else {
            return Err(anyhow::anyhow!(t_main(
                "mainPerformance.install.noInstaller",
                None
            )));
        };
        let path = cached_download(
            &d,
            &deps
                .cache_dir
                .join("setup")
                .join(version_folder(&d.version)),
            &deps.http,
        )
        .await?;
        setup = Some(InstallScriptFile {
            sha256: file_sha256(&path).await?,
            path: path.to_string_lossy().into_owned(),
        });
    }

    let pm: ResolvedDownload = match &deps.presentmon {
        Some(pm) => pm.clone(),
        None => PRESENTMON_DOWNLOAD.clone(),
    };
    let presentmon_path = cached_download(
        &pm,
        &deps
            .cache_dir
            .join("presentmon")
            .join(version_folder(&pm.version)),
        &deps.http,
    )
    .await?;
    // Next to helper.ps1, where the install script takes it from (the helper checks its pinned hash before each
    // run).
    tokio::fs::copy(&presentmon_path, deps.cache_dir.join(PRESENTMON_FILE)).await?;

    let with_pawnio = setup.is_some();
    let script = install_script(&InstallScriptOptions {
        helper: InstallScriptFile {
            path: helper_path.to_string_lossy().into_owned(),
            sha256: sha256(text),
        },
        modules: InstallScriptModules {
            sha256: file_sha256(&modules_path).await?,
            path: modules_path.to_string_lossy().into_owned(),
            module,
        },
        setup,
        user_sid: deps.user_sid.clone(),
    })?;
    let code = elevate(
        deps.run_elevated.as_ref(),
        "powershell.exe",
        &encoded_power_shell_args(&script),
    )
    .await;
    if code == Some(INSTALL_EXIT.ok) {
        deps.http.log.info(format!(
            "power helper installed ({module}{})",
            if with_pawnio { ", with PawnIO" } else { "" }
        ));
        return Ok(InstallResult::Ok);
    }
    let message = install_exit_text(code);
    deps.http
        .log
        .warn(format!("power helper install: {message}"));
    Ok(InstallResult::Failed {
        cancelled: code == Some(INSTALL_EXIT.cancelled),
        message,
    })
}

pub async fn install_helper(deps: &InstallDeps, module: HelperModule) -> InstallResult {
    match install_steps(deps, module).await {
        Ok(result) => result,
        Err(err) => {
            let message = err.to_string();
            deps.http
                .log
                .warn(format!("power helper install failed: {message}"));
            InstallResult::Failed {
                cancelled: false,
                message,
            }
        }
    }
}

/// What [`remove_helper`] needs (`Pick<InstallDeps, 'runElevated'> & { log }`).
#[derive(Clone)]
pub struct RemoveHelperDeps {
    pub run_elevated: Option<RunElevatedFn>,
    pub log: Logger,
}

pub async fn remove_helper(deps: &RemoveHelperDeps) -> InstallResult {
    let code = elevate(
        deps.run_elevated.as_ref(),
        "powershell.exe",
        &encoded_power_shell_args(&remove_script()),
    )
    .await;
    if code == Some(INSTALL_EXIT.ok) {
        deps.log.info("power helper removed");
        return InstallResult::Ok;
    }
    let message = install_exit_text(code);
    deps.log.warn(format!("power helper removal: {message}"));
    InstallResult::Failed {
        cancelled: code == Some(INSTALL_EXIT.cancelled),
        message,
    }
}
