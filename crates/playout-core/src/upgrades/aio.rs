//! DLSS 5 through the DLSS AiO Swapper app (github.com/machiavelli31/DLSS-AiO-Swapper, MIT): its portable exe is
//! downloaded from its GitHub releases (checked against GitHub's SHA-256 of the file) and started on its own. The app
//! takes no command-line arguments, so a game is "focused" by listing its folder in the app's library before it
//! starts (docs/research/upgrades/aio-compact.md, part A).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::translate_vars;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::emulator_setup::sources::digest_hex;
use crate::emulator_setup::types::ResolvedDownload;
use crate::i18n::t_main;
use crate::util::fs::{error_code, list_dir, path_exists, read_text_if_exists};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};

const RELEASE_API: &str =
    "https://api.github.com/repos/machiavelli31/DLSS-AiO-Swapper/releases/latest";
const DOWNLOAD_PREFIX: &str =
    "https://github.com/machiavelli31/DLSS-AiO-Swapper/releases/download/";
static PORTABLE_EXE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u:^DLSS-AiO-Swapper-[0-9.]+-portable\.exe$)").expect("static pattern")
});
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9.]+[0-9]").expect("static pattern"));
static STEAM_FOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u:[\\/]steamapps[\\/]common[\\/])").expect("static pattern"));
/// The folder (inside the tools folder) holding the downloaded app.
pub const AIO_FOLDER: &str = "DLSS-AiO-Swapper";

/// The newest DLSS AiO Swapper portable release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AioRelease {
    /// "3.0.15".
    pub version: String,
    pub url: String,
    /// Size in bytes, when GitHub gives it.
    pub size: Option<u64>,
    /// GitHub's SHA-256 of the file (lower-case hex); None when GitHub has none (then it is not downloaded).
    pub sha256: Option<String>,
    /// "DLSS-AiO-Swapper-3.0.15-portable.exe".
    pub file_name: String,
}

/// `fetchJson(url)`.
pub type FetchJsonFn = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

/// `download(d, dir)`: the file's path once it is downloaded and checked.
pub type AioDownloadFn = Arc<
    dyn Fn(ResolvedDownload, &Path) -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync,
>;

/// What [`latest_aio_swapper`] needs.
#[derive(Clone)]
pub struct LatestAioSwapperDeps {
    pub fetch_json: FetchJsonFn,
}

/// What [`ensure_aio_swapper`] needs.
#[derive(Clone)]
pub struct EnsureAioSwapperDeps {
    pub download: AioDownloadFn,
}

/// JavaScript's truthiness of a JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// The newest DLSS AiO Swapper portable exe from its GitHub, or None when the release has none.
pub async fn latest_aio_swapper(deps: &LatestAioSwapperDeps) -> anyhow::Result<Option<AioRelease>> {
    let release = (deps.fetch_json)(RELEASE_API).await?;
    Ok(portable_release(&release))
}

fn portable_release(release: &Value) -> Option<AioRelease> {
    let release = release.as_object()?;
    if truthy(release.get("draft")) {
        return None;
    }
    let (exe, name) = release.get("assets")?.as_array()?.iter().find_map(|a| {
        let name = a.get("name")?.as_str()?;
        PORTABLE_EXE.is_match(name).then_some((a, name))
    })?;
    let url = exe.get("browser_download_url")?.as_str()?;
    if !url.starts_with(DOWNLOAD_PREFIX) {
        return None;
    }
    let text = |key: &str| {
        release
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let tag = text("tag_name").or_else(|| text("name")).unwrap_or("");
    let tag = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let version = if tag.is_empty() {
        VERSION.find(name).map_or("latest", |m| m.as_str())
    } else {
        tag
    };
    Some(AioRelease {
        version: version.to_string(),
        url: url.to_string(),
        size: exe
            .get("size")
            .and_then(Value::as_f64)
            .filter(|size| *size > 0.0)
            .map(|size| size as u64),
        sha256: digest_hex(exe.get("digest").and_then(Value::as_str)),
        file_name: name.to_string(),
    })
}

/// The ensure_aio_swapper calls, one after the other (the lock is handed on in the order it was asked for).
static ENSURE_QUEUE: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The path of the app's portable exe in `<tools_dir>\DLSS-AiO-Swapper`, downloading `release` first when that
/// version is not there. The download is checked against GitHub's SHA-256 (none published: nothing is downloaded).
/// Older versions are removed afterwards when they are not in use. Calls run one at a time (two games opening DLSS 5
/// at once would share one download file), so a later call finds the file the earlier one downloaded.
pub async fn ensure_aio_swapper(
    release: &AioRelease,
    tools_dir: &Path,
    deps: &EnsureAioSwapperDeps,
) -> anyhow::Result<PathBuf> {
    let _turn = ENSURE_QUEUE.lock().await;
    ensure_now(release, tools_dir, deps).await
}

/// ensure_aio_swapper's work, for one call at a time.
async fn ensure_now(
    release: &AioRelease,
    tools_dir: &Path,
    deps: &EnsureAioSwapperDeps,
) -> anyhow::Result<PathBuf> {
    if !PORTABLE_EXE.is_match(&release.file_name) {
        return Err(anyhow!(
            "DLSS AiO Swapper: unexpected file name {}",
            release.file_name
        ));
    }
    let dir = tools_dir.join(AIO_FOLDER);
    let target = dir.join(&release.file_name);
    if path_exists(&target).await {
        return Ok(target);
    }
    if !release.url.starts_with(DOWNLOAD_PREFIX) {
        return Err(anyhow!(
            "DLSS AiO Swapper: refusing a download from outside its GitHub: {}",
            release.url
        ));
    }
    let Some(sha256) = release.sha256.as_deref().filter(|hash| !hash.is_empty()) else {
        return Err(anyhow!(t_main(
            "mainUpgrades.aio.noChecksum",
            Some(&translate_vars! { "version" => &release.version }),
        )));
    };
    let path = (deps.download)(
        ResolvedDownload {
            version: release.version.clone(),
            url: release.url.clone(),
            file_name: release.file_name.clone(),
            sha256: Some(sha256.to_lowercase()),
            size: release.size,
        },
        &dir,
    )
    .await?;
    // Older copies go (one still running is locked and stays until next time).
    for entry in list_dir(&dir).await {
        if entry.name.to_lowercase() == release.file_name.to_lowercase()
            || !PORTABLE_EXE.is_match(&entry.name)
        {
            continue;
        }
        let options = RmOptions {
            force: true,
            ..RmOptions::default()
        };
        let _ = rm(dir.join(&entry.name), options).await;
    }
    Ok(path)
}

/// The app's library file (%APPDATA%\dlss5-swapper\library.json; the portable and installed builds share it).
/// `app_data` defaults to %APPDATA%.
pub fn aio_library_file(app_data: Option<&Path>) -> PathBuf {
    let app_data = match app_data {
        Some(dir) => dir.to_path_buf(),
        None => std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_default(),
    };
    app_data.join("dlss5-swapper").join("library.json")
}

/// The app's library when it has never run.
fn default_library() -> Map<String, Value> {
    [
        ("folders", json!([])),
        ("excludedRoots", json!([])),
        ("manual", json!([])),
        ("posters", json!({})),
        ("hidden", json!([])),
        ("scans", json!({})),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

/// Adds `game_dir` to the app's hand-added games ("manual" in library.json; the file is created with the app's
/// defaults when missing). Steam games are found by the app itself and are left out. Returns false when nothing was
/// changed (already listed, a Steam folder, or an unreadable library, which is never overwritten).
pub async fn add_to_aio_library(library_file: &Path, game_dir: &Path) -> anyhow::Result<bool> {
    if STEAM_FOLDER.is_match(&game_dir.to_string_lossy()) {
        return Ok(false);
    }
    let dir = resolve(game_dir).to_string_lossy().into_owned();
    let mut library = match read_text_if_exists(library_file).await {
        None => default_library(),
        Some(text) => match serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) {
            Ok(Value::Object(library)) => library,
            _ => return Ok(false),
        },
    };
    let mut manual = match library.get("manual") {
        Some(Value::Array(manual)) => manual.clone(),
        _ => Vec::new(),
    };
    let listed = manual.iter().filter_map(Value::as_str).any(|p| {
        // Node's resolve('') is the current folder.
        let p = if p.is_empty() { "." } else { p };
        resolve(p).to_string_lossy().to_lowercase() == dir.to_lowercase()
    });
    if listed {
        return Ok(false);
    }
    manual.push(Value::String(dir));
    library.insert("manual".to_string(), Value::Array(manual));
    if let Some(parent) = library_file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut part = library_file.as_os_str().to_os_string();
    part.push(".playout-tmp");
    let part = PathBuf::from(part);
    tokio::fs::write(&part, serde_json::to_string_pretty(&library)?).await?;
    tokio::fs::rename(&part, library_file).await?;
    Ok(true)
}

/// The options of a [`SpawnDetached`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnDetachedOptions {
    pub cwd: PathBuf,
}

/// Starts a program on its own (not tied to PlayOut, no window of PlayOut's console): `(file, args, options)`.
/// Resolves once it has started and fails when it cannot start (blocked by antivirus or SmartScreen, the file gone).
pub type SpawnDetached = Arc<
    dyn Fn(&Path, &[String], SpawnDetachedOptions) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

/// The real [`SpawnDetached`]: a detached child process, its output ignored, never waited for.
pub fn spawn_detached(
    file: &Path,
    args: &[String],
    options: SpawnDetachedOptions,
) -> BoxFuture<'static, anyhow::Result<()>> {
    let file = file.to_path_buf();
    let args = args.to_vec();
    async move {
        let mut command = std::process::Command::new(&file);
        command
            .args(&args)
            .current_dir(&options.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // What libuv sets for `detached: true`.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // The child leads its own session (what libuv does for `detached`), so it outlives the terminal PlayOut was
            // started from.
            // SAFETY: the closure runs in the child between fork and exec and only calls setsid(), which is
            // async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        // Tokio reaps the child when it exits; dropping the handle neither waits for it nor ends it.
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(false);
        match command.spawn() {
            Ok(child) => {
                drop(child);
                Ok(())
            }
            Err(err) => {
                // Node's text of it: "spawn <file> ENOENT".
                let code = error_code(&err);
                let message = if code.is_empty() {
                    format!("spawn {}: {err}", file.display())
                } else {
                    format!("spawn {} {code}", file.display())
                };
                Err(anyhow::Error::new(err).context(message))
            }
        }
    }
    .boxed()
}

/// What [`open_aio_swapper`] needs.
#[derive(Clone)]
pub struct OpenAioSwapperDeps {
    pub spawn_detached: SpawnDetached,
    /// Whether the app is running now (true when nobody can tell); without it the library is left alone.
    pub is_app_running: Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>>,
    /// Default: aio_library_file().
    pub library_file: Option<PathBuf>,
}

/// Opens DLSS AiO Swapper. The app takes no arguments (a second start only brings its window forward), so when
/// `install_dir` is given and `deps.is_app_running` says the app is closed, the game's folder is first added to its
/// library (the app saves its whole library over outside edits while it runs). Fails when the exe is missing or the
/// app fails to start.
pub async fn open_aio_swapper(
    exe: &Path,
    install_dir: Option<&Path>,
    deps: &OpenAioSwapperDeps,
) -> anyhow::Result<()> {
    if !path_exists(exe).await {
        return Err(anyhow!(t_main("mainUpgrades.aio.notDownloaded", None)));
    }
    let install_dir = install_dir.filter(|dir| !dir.as_os_str().is_empty());
    if let (Some(install_dir), Some(is_app_running)) = (install_dir, &deps.is_app_running) {
        if !is_app_running().await {
            let library_file = deps
                .library_file
                .clone()
                .unwrap_or_else(|| aio_library_file(None));
            // The app then opens without the game listed.
            let _ = add_to_aio_library(&library_file, install_dir).await;
        }
    }
    let cwd = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    (deps.spawn_detached)(exe, &[], SpawnDetachedOptions { cwd })
        .await
        .map_err(|err| {
            let message = format!(
                "DLSS AiO Swapper could not start (was it blocked by antivirus or SmartScreen?): {err}"
            );
            err.context(message)
        })
}
