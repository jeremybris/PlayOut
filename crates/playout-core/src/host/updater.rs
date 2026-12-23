//! electron-updater's `autoUpdater`, the part PlayOut uses (`crate::updates` drives it through its `UpdaterLike`
//! seam): the newest release of a GitHub repository is looked up, its `latest.yml` read, the installer downloaded
//! and checked against its sha512, and started when the user asks for the install.
//!
//! Nothing happens by itself (electron-updater's `autoDownload` and `autoInstallOnAppQuit` were both switched off by
//! PlayOut, and do not exist here). Failures carry electron-updater's error codes, which `crate::updates` tells
//! apart.
//!
//! PORT-NOTE: electron-updater downloaded only the changed blocks of the installer when the release had a
//! `.blockmap` (differential download). The whole installer is downloaded here; what is installed is the same.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use sha2::{Digest, Sha512};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use super::{Host, Unsubscribe};

/// `setFeedURL({ provider: 'github', owner, repo })`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubFeed {
    pub owner: String,
    pub repo: String,
}

/// One file of a release (`latest.yml`'s `files` entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateFileInfo {
    /// The file's name in the release, or a whole address.
    pub url: String,
    /// Base64 of the file's SHA-512.
    pub sha512: String,
    pub size: Option<u64>,
}

/// electron-updater's `UpdateInfo`: what `latest.yml` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub files: Vec<UpdateFileInfo>,
    pub path: String,
    pub sha512: String,
    pub release_date: Option<String>,
}

/// electron-updater's `ProgressInfo` (the `download-progress` event).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgressInfo {
    /// 0 to 100.
    pub percent: f64,
    pub transferred: u64,
    pub total: u64,
    pub bytes_per_second: f64,
}

/// An updater failure, with electron-updater's `code` (`ERR_UPDATER_LATEST_VERSION_NOT_FOUND`, ...) and, for a
/// plain HTTP failure, the status.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct UpdaterError {
    pub code: String,
    pub status_code: Option<u16>,
    pub message: String,
}

impl UpdaterError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            status_code: None,
            message: message.into(),
        }
    }
}

/// The events of electron-updater's `autoUpdater` (`updater.on(name, ...)`).
#[derive(Debug, Clone, PartialEq)]
pub enum UpdaterEvent {
    /// `checking-for-update`
    CheckingForUpdate,
    /// `update-available`
    UpdateAvailable(UpdateInfo),
    /// `update-not-available`
    UpdateNotAvailable(UpdateInfo),
    /// `download-progress`
    DownloadProgress(ProgressInfo),
    /// `update-downloaded`
    UpdateDownloaded(UpdateInfo),
    /// `error`: also sent when a call fails, beside the error the call returns.
    Error(UpdaterError),
}

pub type UpdaterListener = Arc<dyn Fn(&UpdaterEvent) + Send + Sync>;

#[derive(Default)]
struct UpdaterState {
    feed: Option<GithubFeed>,
    /// The release the last check found newer, with its tag.
    available: Option<(UpdateInfo, String)>,
    /// The checked installer of `available`.
    downloaded: Option<PathBuf>,
    next_listener: u64,
}

/// The app updater. One for the whole run.
pub struct AppUpdater {
    host: Arc<dyn Host>,
    base_url: String,
    state: Mutex<UpdaterState>,
    listeners: Arc<Mutex<Vec<(u64, UpdaterListener)>>>,
}

impl AppUpdater {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self::with_base_url(host, "https://github.com")
    }

    /// For tests: releases are looked up under `base_url` instead of github.com.
    pub fn with_base_url(host: Arc<dyn Host>, base_url: &str) -> Self {
        Self {
            host,
            base_url: base_url.trim_end_matches('/').to_string(),
            state: Mutex::new(UpdaterState::default()),
            listeners: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// `updater.setFeedURL({ provider: 'github', owner, repo })`.
    pub fn set_feed_url(&self, feed: GithubFeed) {
        self.state.lock().feed = Some(feed);
    }

    /// `updater.on(...)`: every event goes to `listener`.
    pub fn on(&self, listener: UpdaterListener) -> Unsubscribe {
        let id = {
            let mut state = self.state.lock();
            state.next_listener += 1;
            state.next_listener
        };
        self.listeners.lock().push((id, listener));
        let listeners = Arc::downgrade(&self.listeners);
        Box::new(move || {
            if let Some(listeners) = listeners.upgrade() {
                listeners.lock().retain(|(other, _)| *other != id);
            }
        })
    }

    fn emit(&self, event: UpdaterEvent) {
        let listeners: Vec<UpdaterListener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&event);
        }
    }

    fn fail<T>(&self, err: UpdaterError) -> Result<T, UpdaterError> {
        self.emit(UpdaterEvent::Error(err.clone()));
        Err(err)
    }

    /// `updater.checkForUpdates()`: `Ok(None)` when this copy cannot update itself (a development build), with no
    /// event; otherwise what the newest release is, after `update-available` or `update-not-available`.
    pub async fn check_for_updates(&self) -> Result<Option<UpdateInfo>, UpdaterError> {
        if !self.host.is_packaged() {
            info!("update check skipped: not a packaged build");
            return Ok(None);
        }
        self.emit(UpdaterEvent::CheckingForUpdate);
        let (update, tag) = match self.fetch_latest().await {
            Ok(found) => found,
            Err(err) => return self.fail(err),
        };
        if is_newer_version(&update.version, &self.host.version()) {
            {
                let mut state = self.state.lock();
                state.available = Some((update.clone(), tag));
                state.downloaded = None;
            }
            self.emit(UpdaterEvent::UpdateAvailable(update.clone()));
        } else {
            self.state.lock().available = None;
            self.emit(UpdaterEvent::UpdateNotAvailable(update.clone()));
        }
        Ok(Some(update))
    }

    /// `updater.downloadUpdate()`: download the installer of the update the last check found and check its sha512.
    pub async fn download_update(&self) -> Result<PathBuf, UpdaterError> {
        let Some((update, tag)) = self.state.lock().available.clone() else {
            return self.fail(UpdaterError::new(
                "ERR_UPDATER_NO_CHECKED",
                "Please check update first",
            ));
        };
        match self.download(&update, &tag).await {
            Ok(path) => {
                self.state.lock().downloaded = Some(path.clone());
                self.emit(UpdaterEvent::UpdateDownloaded(update));
                Ok(path)
            }
            Err(err) => self.fail(err),
        }
    }

    /// `updater.quitAndInstall(isSilent, isForceRunAfter)`: start the downloaded installer and quit PlayOut (through
    /// [`super::AppHost::quit`], so the closing saves run). Nothing happens when no update is downloaded.
    pub fn quit_and_install(&self, is_silent: bool, is_force_run_after: bool) {
        let Some(installer) = self.state.lock().downloaded.clone() else {
            warn!("no update is downloaded: nothing to install");
            return;
        };
        let mut args = vec!["--updated".to_string()];
        if is_silent {
            args.push("/S".to_string());
        }
        if is_force_run_after {
            args.push("--force-run".to_string());
        }
        match start_installer(&installer, &args) {
            Ok(()) => {
                info!("installer started: {}", installer.display());
                self.host.quit();
            }
            Err(err) => {
                let err = UpdaterError::new(
                    "ERR_UPDATER_INSTALL",
                    format!("Cannot start the installer: {err}"),
                );
                warn!("{err}");
                self.emit(UpdaterEvent::Error(err));
            }
        }
    }

    fn client(&self) -> Result<reqwest::Client, UpdaterError> {
        // Unlike the other clients, not `no_proxy()`: electron-updater went through Chromium's network, which uses the
        // PC's proxy.
        reqwest::Client::builder()
            .user_agent(format!("PlayOut/{} updater", self.host.version()))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| UpdaterError::new("ERR_UPDATER_HTTP", err.to_string()))
    }

    fn feed(&self) -> Result<GithubFeed, UpdaterError> {
        self.state
            .lock()
            .feed
            .clone()
            .ok_or_else(|| UpdaterError::new("ERR_UPDATER_NO_FEED", "No update feed is set"))
    }

    /// The newest release's `latest.yml` and its tag.
    async fn fetch_latest(&self) -> Result<(UpdateInfo, String), UpdaterError> {
        let feed = self.feed()?;
        let client = self.client()?;
        let releases = format!("{}/{}/{}/releases", self.base_url, feed.owner, feed.repo);

        // GitHub answers /releases/latest with the release as JSON when asked for JSON.
        let latest_url = format!("{releases}/latest");
        let not_found = |why: String| {
            UpdaterError::new(
                "ERR_UPDATER_LATEST_VERSION_NOT_FOUND",
                format!(
                    "Unable to find latest version on GitHub ({latest_url}), please ensure a production release exists: {why}"
                ),
            )
        };
        let response = client
            .get(&latest_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|err| not_found(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(not_found(format!("HttpError: {}", status.as_u16())));
        }
        let body = response
            .text()
            .await
            .map_err(|err| not_found(err.to_string()))?;
        let tag = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|release| {
                release
                    .get("tag_name")
                    .and_then(|tag| tag.as_str())
                    .map(str::to_string)
            })
            .filter(|tag| !tag.is_empty())
            .ok_or_else(|| {
                UpdaterError::new(
                    "ERR_UPDATER_NO_PUBLISHED_VERSIONS",
                    "No published versions on GitHub",
                )
            })?;

        let channel_file = channel_file_name();
        let channel_url = format!("{releases}/download/{tag}/{channel_file}");
        let channel_missing = |why: String| {
            UpdaterError::new(
                "ERR_UPDATER_CHANNEL_FILE_NOT_FOUND",
                format!(
                    "Cannot find {channel_file} in the latest release artifacts ({channel_url}): {why}"
                ),
            )
        };
        let response = client
            .get(&channel_url)
            .send()
            .await
            .map_err(|err| channel_missing(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(channel_missing(format!("HttpError: {}", status.as_u16())));
        }
        let text = response
            .text()
            .await
            .map_err(|err| channel_missing(err.to_string()))?;
        let update = parse_update_info(&text).ok_or_else(|| {
            UpdaterError::new(
                "ERR_UPDATER_INVALID_UPDATE_INFO",
                format!("Cannot parse update info from {channel_file} in the latest release artifacts ({channel_url})"),
            )
        })?;
        Ok((update, tag))
    }

    async fn download(&self, update: &UpdateInfo, tag: &str) -> Result<PathBuf, UpdaterError> {
        let feed = self.feed()?;
        let file = installer_file(update).ok_or_else(|| {
            UpdaterError::new(
                "ERR_UPDATER_NO_FILES_PROVIDED",
                "The release has no installer for this system",
            )
        })?;
        let url = if file.url.starts_with("http://") || file.url.starts_with("https://") {
            file.url.clone()
        } else {
            format!(
                "{}/{}/{}/releases/download/{tag}/{}",
                self.base_url, feed.owner, feed.repo, file.url
            )
        };
        // Only the last part of the name: a release cannot write outside the folder.
        let name = file
            .url
            .rsplit(['/', '\\'])
            .next()
            .map(|name| name.split(['?', '#']).next().unwrap_or(name))
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .unwrap_or("PlayOut-update.exe")
            .to_string();
        let dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("playout-updater")
            .join("pending");
        let io_error = |err: std::io::Error| UpdaterError::new("ERR_UPDATER_IO", err.to_string());
        tokio::fs::create_dir_all(&dir).await.map_err(io_error)?;
        let target = dir.join(&name);
        remove_other_downloads(&dir, &target).await;

        // Downloaded by an earlier try and still whole: used as it is.
        if sha512_of_file(&target).await.as_deref() == Some(file.sha512.as_str()) {
            return Ok(target);
        }

        let client = self.client()?;
        let http_error = |err: reqwest::Error| UpdaterError {
            code: "ERR_UPDATER_HTTP".to_string(),
            status_code: err.status().map(|s| s.as_u16()),
            message: err.to_string(),
        };
        let mut response = client.get(&url).send().await.map_err(http_error)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            return Err(UpdaterError {
                code: "ERR_UPDATER_HTTP".to_string(),
                status_code: Some(status),
                message: format!("HttpError: {status} downloading {url}"),
            });
        }
        let total = response.content_length().or(file.size).unwrap_or(0);
        let partial = dir.join(format!("{name}.part"));
        let mut out = tokio::fs::File::create(&partial).await.map_err(io_error)?;
        let mut hasher = Sha512::new();
        let mut transferred: u64 = 0;
        let started = Instant::now();
        let mut reported = Instant::now();
        let progress = |transferred: u64| {
            let seconds = started.elapsed().as_secs_f64().max(0.001);
            ProgressInfo {
                percent: if total > 0 {
                    (transferred as f64 / total as f64 * 100.0).min(100.0)
                } else {
                    0.0
                },
                transferred,
                total: total.max(transferred),
                bytes_per_second: transferred as f64 / seconds,
            }
        };
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(err) => {
                    drop(out);
                    let _ = tokio::fs::remove_file(&partial).await;
                    return Err(http_error(err));
                }
            };
            hasher.update(&chunk);
            if let Err(err) = out.write_all(&chunk).await {
                drop(out);
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(io_error(err));
            }
            transferred += chunk.len() as u64;
            // At most once a second, as electron-updater reported it.
            if reported.elapsed() >= Duration::from_secs(1) {
                reported = Instant::now();
                self.emit(UpdaterEvent::DownloadProgress(progress(transferred)));
            }
        }
        out.flush().await.map_err(io_error)?;
        drop(out);
        self.emit(UpdaterEvent::DownloadProgress(progress(transferred)));

        let digest = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        if digest != file.sha512 {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(UpdaterError::new(
                "ERR_CHECKSUM_MISMATCH",
                format!(
                    "sha512 checksum mismatch, expected {}, got {digest}",
                    file.sha512
                ),
            ));
        }
        let _ = tokio::fs::remove_file(&target).await;
        tokio::fs::rename(&partial, &target)
            .await
            .map_err(io_error)?;
        Ok(target)
    }
}

/// Remove what earlier updates left in the download folder: only the file wanted now stays (an installer is 72 MB or
/// more, and its name holds its version). A file in use stays until the next update.
async fn remove_other_downloads(dir: &Path, keep: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let is_file = entry.file_type().await.is_ok_and(|kind| kind.is_file());
        if is_file && entry.path() != keep {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// The file of a release that says what its newest version is, for this system (electron-builder's names).
fn channel_file_name() -> &'static str {
    if cfg!(windows) {
        "latest.yml"
    } else if cfg!(target_os = "macos") {
        "latest-mac.yml"
    } else if cfg!(target_arch = "aarch64") {
        "latest-linux-arm64.yml"
    } else {
        "latest-linux.yml"
    }
}

/// The file to download: the Windows installer on Windows, else the release's main file.
fn installer_file(update: &UpdateInfo) -> Option<UpdateFileInfo> {
    let wanted = if cfg!(windows) { ".exe" } else { "" };
    update
        .files
        .iter()
        .find(|file| {
            file.url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(wanted)
        })
        .or(update.files.first())
        .cloned()
}

async fn sha512_of_file(path: &Path) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut hasher = Sha512::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).await.ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(base64::engine::general_purpose::STANDARD.encode(hasher.finalize()))
}

/// Start the installer on its own, so it outlives PlayOut (it waits for PlayOut to close, then replaces it).
fn start_installer(installer: &Path, args: &[String]) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        let spawned = Command::new(installer)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0000_0008 | 0x0000_0200)
            .spawn();
        match spawned {
            Ok(_) => Ok(()),
            // ERROR_ELEVATION_REQUIRED: an install for all users. Windows asks the user (electron-updater shipped
            // elevate.exe for this).
            Err(err) if err.raw_os_error() == Some(740) => super::os::win::shell_execute(
                "runas",
                &installer.to_string_lossy(),
                Some(&args.join(" ")),
            ),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (installer, args);
        Err(super::unsupported("installing an update"))
    }
}

/// Read a `latest.yml` (electron-builder's update info): a small, fixed YAML shape, read line by line.
pub fn parse_update_info(text: &str) -> Option<UpdateInfo> {
    fn unquote(value: &str) -> String {
        let value = value.trim();
        let quoted = value.len() >= 2
            && ((value.starts_with('\'') && value.ends_with('\''))
                || (value.starts_with('"') && value.ends_with('"')));
        if quoted {
            value[1..value.len() - 1].to_string()
        } else {
            value.to_string()
        }
    }

    let mut version = String::new();
    let mut path = String::new();
    let mut sha512 = String::new();
    let mut release_date = None;
    let mut files: Vec<UpdateFileInfo> = Vec::new();
    let mut in_files = false;

    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('-');
        let mut entry = line.trim_start();
        let starts_item = entry.starts_with("- ");
        if starts_item {
            entry = entry[2..].trim_start();
        }
        let Some((key, value)) = entry.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = unquote(value);
        if !indented {
            in_files = key == "files";
            match key {
                "version" => version = value,
                "path" => path = value,
                "sha512" => sha512 = value,
                "releaseDate" => release_date = Some(value),
                _ => {}
            }
            continue;
        }
        if !in_files {
            continue;
        }
        if starts_item {
            files.push(UpdateFileInfo {
                url: String::new(),
                sha512: String::new(),
                size: None,
            });
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        match key {
            "url" => file.url = value,
            "sha512" => file.sha512 = value,
            "size" => file.size = value.parse().ok(),
            _ => {}
        }
    }

    files.retain(|file| !file.url.is_empty());
    if files.is_empty() && !path.is_empty() {
        files.push(UpdateFileInfo {
            url: path.clone(),
            sha512: sha512.clone(),
            size: None,
        });
    }
    // The note for older versions behind the number (FRESH_INSTALL_NOTE, crates/xtask/src/dist.rs) is not shown.
    let version = shown_version(&version).to_string();
    if version.is_empty() || files.is_empty() {
        return None;
    }
    Some(UpdateInfo {
        version,
        files,
        path,
        sha512,
        release_date,
    })
}

/// A version without its build part (`0.9.138+Fresh-installation-required` → `0.9.138`).
fn shown_version(version: &str) -> &str {
    version.split('+').next().unwrap_or_default().trim_end()
}

/// A version as numbers and pre-release parts (`v1.2.3-beta.1+build` → `[1, 2, 3]`, `["beta", "1"]`).
fn parse_version(version: &str) -> Option<(Vec<u64>, Vec<String>)> {
    let version = version.trim().trim_start_matches(['v', 'V']);
    let version = version.split('+').next()?;
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let numbers = core
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    if numbers.is_empty() {
        return None;
    }
    let pre = pre
        .map(|pre| pre.split('.').map(str::to_string).collect())
        .unwrap_or_default();
    Some((numbers, pre))
}

/// Whether `candidate` is a later version than `current`, by semantic versioning's order (a pre-release comes
/// before its release). A version that cannot be read is never newer.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    use std::cmp::Ordering;
    let (Some((a, a_pre)), Some((b, b_pre))) = (parse_version(candidate), parse_version(current))
    else {
        return false;
    };
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    match (a_pre.is_empty(), b_pre.is_empty()) {
        (true, true) => return false,
        (true, false) => return true,
        (false, true) => return false,
        (false, false) => {}
    }
    for (x, y) in a_pre.iter().zip(b_pre.iter()) {
        let order = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if order != Ordering::Equal {
            return order == Ordering::Greater;
        }
    }
    a_pre.len() > b_pre.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer_version("0.9.138", "0.9.137"));
        assert!(is_newer_version("v1.0.0", "0.9.137"));
        assert!(is_newer_version("0.10.0", "0.9.137"));
        assert!(!is_newer_version("0.9.137", "0.9.137"));
        assert!(!is_newer_version("0.9.136", "0.9.137"));
        assert!(is_newer_version("1.0.0", "1.0.0-beta.2"));
        assert!(!is_newer_version("1.0.0-beta.2", "1.0.0"));
        assert!(is_newer_version("1.0.0-beta.10", "1.0.0-beta.2"));
        assert!(is_newer_version("1.0.0-beta.2.1", "1.0.0-beta.2"));
        assert!(!is_newer_version("not a version", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "not a version"));
    }

    #[test]
    fn reads_latest_yml() {
        let text = "version: 0.9.137\nfiles:\n  - url: PlayOut-0.9.137-setup.exe\n    sha512: abc+/==\n    size: 123456\npath: PlayOut-0.9.137-setup.exe\nsha512: abc+/==\nreleaseDate: '2026-12-01T10:00:00.000Z'\n";
        let update = parse_update_info(text).expect("parsed");
        assert_eq!(update.version, "0.9.137");
        let noted = text.replacen("0.9.137", "0.9.138+Fresh-installation-required", 1);
        assert_eq!(parse_update_info(&noted).expect("parsed").version, "0.9.138");
        assert!(is_newer_version("0.9.138+Fresh-installation-required", "0.9.137"));
        assert_eq!(update.path, "PlayOut-0.9.137-setup.exe");
        assert_eq!(update.sha512, "abc+/==");
        assert_eq!(
            update.release_date.as_deref(),
            Some("2026-12-01T10:00:00.000Z")
        );
        assert_eq!(
            update.files,
            vec![UpdateFileInfo {
                url: "PlayOut-0.9.137-setup.exe".to_string(),
                sha512: "abc+/==".to_string(),
                size: Some(123456),
            }]
        );
    }

    #[test]
    fn a_yml_without_files_uses_its_path() {
        let update =
            parse_update_info("version: 1.2.3\npath: a.exe\nsha512: xyz\n").expect("parsed");
        assert_eq!(update.files.len(), 1);
        assert_eq!(update.files[0].url, "a.exe");
        assert_eq!(update.files[0].sha512, "xyz");
        assert_eq!(parse_update_info("files:\n  - url: a.exe\n"), None);
        assert_eq!(parse_update_info(""), None);
    }

    #[tokio::test]
    async fn only_the_wanted_download_is_kept() {
        let dir = crate::host::testing::TempDir::new("updater-pending");
        for name in ["old-setup.exe", "old-setup.exe.part", "new-setup.exe"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        remove_other_downloads(dir.path(), &dir.path().join("new-setup.exe")).await;
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["new-setup.exe"]);
        // A folder that is not there is no error.
        remove_other_downloads(&dir.path().join("none"), dir.path()).await;
    }

    #[tokio::test]
    async fn a_development_build_does_not_check() {
        let host = crate::host::testing::FakeHost::new();
        host.set_packaged(false);
        let updater = AppUpdater::new(host.clone());
        updater.set_feed_url(GithubFeed {
            owner: "o".to_string(),
            repo: "r".to_string(),
        });
        assert_eq!(updater.check_for_updates().await, Ok(None));
        // Nothing checked, nothing to download or install.
        let err = updater.download_update().await.expect_err("no update");
        assert_eq!(err.code, "ERR_UPDATER_NO_CHECKED");
        updater.quit_and_install(true, true);
        assert!(!host.calls().iter().any(|call| call == "quit"));
    }
}
