//! Downloads a public Google Drive folder that holds an unpacked, ready-to-run emulator folder (RPCS3: the user's own
//! preconfigured copy; docs/emulator-setup.md, "RPCS3 from Google Drive"; port of
//! `src/main/emulator-setup/drive-folder.ts`). The folder is listed recursively through Drive's embedded folder view
//! (no key, no sign-in), then each file is downloaded on its own:
//!
//! - bounded concurrency for listings and downloads; 429 / 5xx / network errors are retried with a growing delay;
//! - caps on the number of files, folders and the depth, so a wrong folder id cannot run away;
//! - names are sanitised (no path traversal, no characters or names Windows rejects); entries that cannot be made
//!   safe, and duplicate names (Drive allows them, Windows does not), are skipped with a warning;
//! - every file is written to `<name>.playout-part` and renamed when complete, so a file that exists under its own
//!   name is complete: a run that broke off resumes by downloading only the files that are missing.

use std::collections::HashSet;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::download::{
    AbortError, FetchMethod, FetchRequest, FetchResponse, Headers, HttpDeps, HttpError, USER_AGENT,
};
use crate::i18n::t_main;
use crate::util::fs::{rename_retry, RenameRetryOptions};
use crate::util::google_drive::{drive_file_url, drive_listing_url, parse_drive_listing};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

/// The 'drive-folder' source (TS `Extract<SourceSpec, { kind: 'drive-folder' }>`).
///
/// PORT-NOTE: Rust cannot name one variant of an enum as a type, so the variant's fields are this struct.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DriveFolderSource {
    pub folder_id: String,
    /// Top-level entries left out (e.g. 'log'), compared without case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<Vec<String>>,
}

/// A file of the folder: its Drive id and its path relative to the folder (OS separators, sanitised).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DriveTreeFile {
    pub id: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DriveFolderProgress {
    /// Files present so far (already there from an earlier attempt, or downloaded).
    pub files_done: usize,
    pub files_total: usize,
    /// Bytes downloaded in this run (files already there are not counted).
    pub bytes_done: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DriveFolderOptions {
    /// Listing and download requests at once (default 6).
    pub concurrency: Option<usize>,
    /// At most this many files (default 5000).
    pub max_files: Option<usize>,
    /// At most this many folders, the top one included (default 2000).
    pub max_folders: Option<usize>,
    /// At most this many folder levels below the top one (default 16).
    pub max_depth: Option<usize>,
    /// Attempts per request (default 5).
    pub attempts: Option<u32>,
}

/// What [`download_drive_folder`] did: the folder's file count, and how many of them this run downloaded.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DownloadDriveFolderResult {
    pub files: usize,
    pub downloaded: usize,
}

/// Written into the installed folder: marks an install from a Drive folder (its settings win; see service.rs).
pub const DRIVE_MARKER: &str = ".playout-drive.json";

/// The options with their defaults filled in (`{ ...DEFAULTS, ...options }`).
#[derive(Debug, Clone, Copy)]
struct Resolved {
    concurrency: usize,
    max_files: usize,
    max_folders: usize,
    max_depth: usize,
    attempts: u32,
}

impl Resolved {
    fn of(options: Option<DriveFolderOptions>) -> Self {
        let options = options.unwrap_or_default();
        Resolved {
            concurrency: options.concurrency.unwrap_or(6),
            max_files: options.max_files.unwrap_or(5000),
            max_folders: options.max_folders.unwrap_or(2000),
            max_depth: options.max_depth.unwrap_or(16),
            attempts: options.attempts.unwrap_or(5),
        }
    }

    fn options(self) -> DriveFolderOptions {
        DriveFolderOptions {
            concurrency: Some(self.concurrency),
            max_files: Some(self.max_files),
            max_folders: Some(self.max_folders),
            max_depth: Some(self.max_depth),
            attempts: Some(self.attempts),
        }
    }
}

const LISTING_TIMEOUT_MS: u64 = 30_000;
/// A download that sends nothing for this long is abandoned (and retried).
const STALL_TIMEOUT_MS: u64 = 60_000;
const MAX_DELAY_MS: u64 = 60_000;
const PART_SUFFIX: &str = ".playout-part";

static RESERVED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)").expect("static regex")
});

/// One path segment made safe to create on Windows, or `None` when nothing usable is left ('', '.', '..').
/// Characters Windows rejects (and path separators) become '_'; trailing dots and spaces are dropped (Windows drops
/// them itself); reserved device names (CON, NUL, COM1, ...) get a leading '_'.
pub fn safe_segment(name: &str) -> Option<String> {
    let replaced: String = name
        .chars()
        .map(|c| {
            if (c as u32) < 32 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = js_trim(&replaced).trim_end_matches(['.', ' ']);
    if s.is_empty() || s == "." || s == ".." {
        return None;
    }
    if RESERVED.is_match(s) {
        return Some(format!("_{s}"));
    }
    Some(s.to_string())
}

/// An error retrying cannot fix.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
struct PermanentError(String);

fn permanent(text: impl Into<String>) -> anyhow::Error {
    PermanentError(text.into()).into()
}

fn aborted(signal: Option<&CancellationToken>) -> bool {
    signal.is_some_and(CancellationToken::is_cancelled)
}

fn retryable(err: &anyhow::Error, signal: Option<&CancellationToken>) -> bool {
    if aborted(signal) {
        return false;
    }
    if let Some(http) = err.downcast_ref::<HttpError>() {
        return http.status >= 500 || http.status == 429;
    }
    err.downcast_ref::<PermanentError>().is_none()
}

/// A failed attempt: the error, and the seconds of its answer's Retry-After header (the TS set `retryAfter` on the
/// error object).
struct AttemptError {
    error: anyhow::Error,
    retry_after: f64,
}

impl From<anyhow::Error> for AttemptError {
    fn from(error: anyhow::Error) -> Self {
        AttemptError {
            error,
            retry_after: 0.0,
        }
    }
}

impl From<io::Error> for AttemptError {
    fn from(error: io::Error) -> Self {
        AttemptError::from(anyhow::Error::from(error))
    }
}

/// Seconds of a Retry-After header (capped), or 0.
fn retry_after_ms(err: &AttemptError) -> u64 {
    let after = err.retry_after;
    if after > 0.0 {
        (after * 1000.0).min(MAX_DELAY_MS as f64) as u64
    } else {
        0
    }
}

/// Resolves when `signal` is cancelled (never without one).
async fn until_cancelled(signal: Option<&CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => futures::future::pending::<()>().await,
    }
}

async fn sleep(ms: u64, signal: Option<&CancellationToken>) -> anyhow::Result<()> {
    if ms == 0 {
        return Ok(());
    }
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
        _ = until_cancelled(signal) => Err(AbortError.into()),
    }
}

/// Runs `attempt` up to `attempts` times while the failure is retryable, waiting longer each time.
async fn with_retries<T, F, Fut>(
    what: &str,
    attempts: u32,
    deps: &HttpDeps,
    mut attempt: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, AttemptError>>,
{
    let base = deps.retry_delay_ms.unwrap_or(1000);
    let mut i: u32 = 1;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if i >= attempts || !retryable(&err.error, deps.signal.as_ref()) {
                    return Err(err.error);
                }
                deps.log.warn(format!(
                    "{what}: attempt {i} failed ({}); retrying",
                    err.error
                ));
                let backoff = base
                    .saturating_mul(2u64.saturating_pow(i - 1))
                    .min(MAX_DELAY_MS);
                let after = if base > 0 { retry_after_ms(&err) } else { 0 };
                sleep(backoff.max(after), deps.signal.as_ref()).await?;
            }
        }
        i += 1;
    }
}

// PORT-NOTE: the same client as `download.rs` makes for itself (its `default_fetch` is private to it).
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch: up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
        .unwrap_or_default()
});

/// The global `fetch`: one request through `reqwest`.
fn default_fetch(request: FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> {
    async move {
        let mut builder = match request.method {
            FetchMethod::Get => CLIENT.get(&request.url),
            FetchMethod::Head => CLIENT.head(&request.url),
        };
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let url = response.url().to_string();
        let mut headers = Headers::new();
        for (name, value) in response.headers() {
            headers.append(name.as_str(), &String::from_utf8_lossy(value.as_bytes()));
        }
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(anyhow::Error::from))
            .boxed();
        Ok(FetchResponse {
            status,
            url,
            headers,
            body: Some(body),
        })
    }
    .boxed()
}

/// JS `Number(headers.get(name))`: 0 for a missing or empty header, NaN for one that is not a number.
fn header_number(headers: &Headers, name: &str) -> f64 {
    match headers.get(name) {
        None => 0.0,
        Some(value) => {
            let text = js_trim(&value);
            if text.is_empty() {
                0.0
            } else {
                text.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
    }
}

/// GET with PlayOut's user agent; https only (also after redirects); an error for a non-2xx status. Bounding it in
/// time and cancelling it are the caller's (the original passed a signal on to fetch): the call stops when its
/// future is dropped.
async fn get(url: &str, deps: &HttpDeps) -> Result<FetchResponse, AttemptError> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    headers.insert("User-Agent".to_string(), USER_AGENT.to_string());
    let request = FetchRequest {
        url: url.to_string(),
        method: FetchMethod::Get,
        headers,
    };
    let mut res = match &deps.fetch {
        Some(fetch) => fetch(request).await?,
        None => default_fetch(request).await?,
    };
    if !res.url.is_empty() && !res.url.starts_with("https://") {
        return Err(permanent(format!("refusing a non-https redirect to {}", res.url)).into());
    }
    if !res.ok() {
        // `res.body?.cancel()`: the rest of the answer is not read.
        res.body = None;
        let error = HttpError::new(
            res.status,
            url,
            format!("HTTP {} from Google Drive", res.status),
        );
        let after = header_number(&res.headers, "retry-after");
        return Err(AttemptError {
            error: error.into(),
            retry_after: if after > 0.0 { after } else { 0.0 },
        });
    }
    Ok(res)
}

/// Runs `task` over `items` with at most `limit` at once; the first error stops the others from starting more.
async fn pool<T, F, Fut>(
    items: Vec<T>,
    limit: usize,
    task: F,
    signal: Option<&CancellationToken>,
) -> anyhow::Result<()>
where
    F: Fn(T) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let workers = limit.min(items.len()).max(1);
    let queue = Mutex::new(items.into_iter());
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let worker = || async {
        loop {
            if failed.lock().is_some() || aborted(signal) {
                break;
            }
            let Some(item) = queue.lock().next() else {
                break;
            };
            if let Err(err) = task(item).await {
                failed.lock().get_or_insert(err);
            }
        }
    };
    futures::future::join_all((0..workers).map(|_| worker())).await;
    if let Some(err) = failed.into_inner() {
        return Err(err);
    }
    if aborted(signal) {
        return Err(AbortError.into());
    }
    Ok(())
}

/// A folder still to list: its Drive id and its sanitised path below the top folder ('' for the top one).
#[derive(Debug, Clone)]
struct Folder {
    id: String,
    path: String,
}

/// Every file of the Drive folder, recursively, with its sanitised relative path. Top-level entries named in
/// `source.skip` (case-insensitive) are left out. Fails when a cap is exceeded or a listing keeps failing.
pub async fn list_drive_folder(
    source: &DriveFolderSource,
    deps: &HttpDeps,
    options: Option<DriveFolderOptions>,
) -> anyhow::Result<Vec<DriveTreeFile>> {
    let o = Resolved::of(options);
    let skip: HashSet<String> = source
        .skip
        .iter()
        .flatten()
        .map(|s| s.to_lowercase())
        .collect();
    let skip = &skip;
    let all_files: Mutex<Vec<DriveTreeFile>> = Mutex::new(Vec::new());
    let files = &all_files;
    let mut folders: usize = 0;
    let mut level: Vec<Folder> = vec![Folder {
        id: source.folder_id.clone(),
        path: String::new(),
    }];
    let mut depth: usize = 0;
    while !level.is_empty() {
        if depth > o.max_depth {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.drive.tooDeep",
                Some(&translate_vars! { "max" => o.max_depth }),
            )));
        }
        folders += level.len();
        if folders > o.max_folders {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.drive.tooManyFolders",
                Some(&translate_vars! { "max" => o.max_folders }),
            )));
        }
        let next_level: Mutex<Vec<Folder>> = Mutex::new(Vec::new());
        let next = &next_level;
        pool(
            std::mem::take(&mut level),
            o.concurrency,
            move |folder: Folder| async move {
                let folder = &folder;
                let what = format!(
                    "Drive folder {}",
                    if folder.path.is_empty() {
                        "(top)"
                    } else {
                        &folder.path
                    }
                );
                let html = with_retries(&what, o.attempts, deps, move || async move {
                    // `AbortSignal.any([deps.signal, AbortSignal.timeout(LISTING_TIMEOUT_MS)])`
                    tokio::select! {
                        biased;
                        result = async {
                            let mut res = get(&drive_listing_url(&folder.id), deps).await?;
                            let text = res.text().await?;
                            // A listing page always has the folder view's markup; anything else (a sign-in page) is
                            // not a listing.
                            if !text.contains("flip-entries") && !text.contains("flip-entry") {
                                let shown = if folder.path.is_empty() {
                                    &source.folder_id
                                } else {
                                    &folder.path
                                };
                                return Err(AttemptError::from(permanent(t_main(
                                    "mainEmulatorSetup.drive.notListed",
                                    Some(&translate_vars! { "folder" => shown }),
                                ))));
                            }
                            Ok(text)
                        } => result,
                        _ = until_cancelled(deps.signal.as_ref()) => {
                            Err(AttemptError::from(anyhow::Error::from(AbortError)))
                        }
                        _ = tokio::time::sleep(Duration::from_millis(LISTING_TIMEOUT_MS)) => {
                            Err(AttemptError::from(anyhow!("The operation was aborted due to timeout")))
                        }
                    }
                })
                .await?;
                let mut seen: HashSet<String> = HashSet::new();
                for entry in parse_drive_listing(&html) {
                    if folder.path.is_empty() && skip.contains(&entry.name.to_lowercase()) {
                        continue;
                    }
                    let name = safe_segment(&entry.name);
                    let shown = if folder.path.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{}{MAIN_SEPARATOR}{}", folder.path, entry.name)
                    };
                    let Some(name) = name else {
                        deps.log.warn(format!(
                            "Drive folder: skipping {shown} (its name cannot be used)"
                        ));
                        continue;
                    };
                    if !seen.insert(name.to_lowercase()) {
                        deps.log.warn(format!(
                            "Drive folder: skipping a second entry named {shown}"
                        ));
                        continue;
                    }
                    let path = if folder.path.is_empty() {
                        name
                    } else {
                        format!("{}{MAIN_SEPARATOR}{name}", folder.path)
                    };
                    if entry.folder == Some(true) {
                        next.lock().push(Folder { id: entry.id, path });
                    } else {
                        let count = {
                            let mut files = files.lock();
                            files.push(DriveTreeFile { id: entry.id, path });
                            files.len()
                        };
                        if count > o.max_files {
                            return Err(permanent(t_main(
                                "mainEmulatorSetup.drive.tooManyFiles",
                                Some(&translate_vars! { "max" => o.max_files }),
                            )));
                        }
                    }
                }
                Ok(())
            },
            deps.signal.as_ref(),
        )
        .await?;
        level = next_level.into_inner();
        depth += 1;
    }
    Ok(all_files.into_inner())
}

static HTML_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)text/html").expect("static regex"));
static HTML_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.html?$").expect("static regex"));

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text: OsString = path.as_os_str().to_os_string();
    text.push(suffix);
    PathBuf::from(text)
}

/// One attempt at a file: the answer's body streamed into `part`. `got` counts the bytes as they come (the caller
/// takes them back when the attempt fails); `on_chunk` is called for every chunk, before it is written.
async fn fetch_into(
    file: &DriveTreeFile,
    part: &Path,
    deps: &HttpDeps,
    got: &AtomicU64,
    on_chunk: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, AttemptError> {
    let mut res = get(&drive_file_url(&file.id), deps).await?;
    // Drive answers a quota or sign-in problem with a web page instead of the file.
    let content_type = res.headers.get("content-type").unwrap_or_default();
    if HTML_TYPE.is_match(&content_type) && !HTML_FILE.is_match(&file.path) {
        res.body = None;
        return Err(anyhow!(t_main("mainEmulatorSetup.drive.webPage", None)).into());
    }
    // Content-Length is the size on the wire: a compressed answer (fetch decompresses it) is checked by nothing
    // but its successful end.
    let encoding = js_trim(&res.headers.get("content-encoding").unwrap_or_default()).to_lowercase();
    let expected: u64 = if !encoding.is_empty() && encoding != "identity" {
        0
    } else {
        let length = header_number(&res.headers, "content-length");
        if length.is_finite() && length > 0.0 {
            length as u64
        } else {
            0
        }
    };
    match res.body.take() {
        None => tokio::fs::write(part, "").await?,
        Some(mut body) => {
            let mut out = tokio::fs::File::create(part).await?;
            let copied: anyhow::Result<()> = async {
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    let n = chunk.len() as u64;
                    got.fetch_add(n, Ordering::SeqCst);
                    on_chunk(n);
                    out.write_all(&chunk).await?;
                }
                Ok(())
            }
            .await;
            // Also after a failure: tokio writes behind the caller's back, and a write still running would land in
            // the file the next attempt starts over (`pipeline` settles only once its file is closed).
            let flushed = out.flush().await;
            copied?;
            flushed?;
        }
    }
    let total = got.load(Ordering::SeqCst);
    if expected != 0 && total != expected {
        return Err(anyhow!("downloaded {total} bytes, expected {expected}").into());
    }
    Ok(total)
}

/// Download one file to `target` (through `<target>.playout-part`); returns its size.
async fn download_one(
    file: &DriveTreeFile,
    target: &Path,
    deps: &HttpDeps,
    attempts: u32,
    on_bytes: &(dyn Fn(i64) + Send + Sync),
) -> anyhow::Result<u64> {
    let part = with_suffix(target, PART_SUFFIX);
    let part_path: &Path = &part;
    let result = async {
        let size = with_retries(&file.path, attempts, deps, move || async move {
            // The stall timer: armed now, and again at every chunk.
            let deadline = Mutex::new(Instant::now() + Duration::from_millis(STALL_TIMEOUT_MS));
            let deadline = &deadline;
            let got = AtomicU64::new(0);
            let on_chunk = move |n: u64| {
                *deadline.lock() = Instant::now() + Duration::from_millis(STALL_TIMEOUT_MS);
                on_bytes(n as i64);
            };
            let stalled = async {
                loop {
                    let at = *deadline.lock();
                    tokio::time::sleep_until(at).await;
                    if *deadline.lock() <= Instant::now() {
                        break;
                    }
                }
            };
            let outcome = tokio::select! {
                biased;
                outcome = fetch_into(file, part_path, deps, &got, &on_chunk) => outcome,
                _ = until_cancelled(deps.signal.as_ref()) => {
                    Err(AttemptError::from(anyhow::Error::from(AbortError)))
                }
                _ = stalled => {
                    Err(AttemptError::from(anyhow!(t_main("mainEmulatorSetup.download.stalled", None))))
                }
            };
            if outcome.is_err() {
                // The bytes of a failed attempt do not count.
                let got = got.load(Ordering::SeqCst);
                if got > 0 {
                    on_bytes(-(got as i64));
                }
            }
            outcome
        })
        .await?;
        rename_retry(part_path, target, RenameRetryOptions::default()).await?;
        Ok(size)
    }
    .await;
    let _ = rm(
        part_path,
        RmOptions {
            force: true,
            ..RmOptions::default()
        },
    )
    .await;
    result
}

/// True when `path` is inside `root` (case-insensitive: Windows paths).
fn inside(root: &Path, path: &Path) -> bool {
    let r = resolve(root).to_string_lossy().to_lowercase();
    let p = resolve(path).to_string_lossy().to_lowercase();
    p.starts_with(&format!("{r}{MAIN_SEPARATOR}"))
}

/// Downloads the Drive folder `source` into `dest`, keeping its layout. Files already in `dest` under their own name
/// (complete, from an earlier attempt) are kept; the rest are downloaded. Returns the file count. `on_progress` is
/// called for every chunk (throttling is the caller's job).
pub async fn download_drive_folder(
    source: &DriveFolderSource,
    dest: impl AsRef<Path>,
    deps: &HttpDeps,
    on_progress: Option<&(dyn Fn(DriveFolderProgress) + Send + Sync)>,
    options: Option<DriveFolderOptions>,
) -> anyhow::Result<DownloadDriveFolderResult> {
    let dest = dest.as_ref();
    let o = Resolved::of(options);
    let files = list_drive_folder(source, deps, Some(o.options())).await?;
    if files.is_empty() {
        return Err(anyhow!(t_main("mainEmulatorSetup.drive.empty", None)));
    }
    tokio::fs::create_dir_all(dest).await?;
    let progress = Mutex::new(DriveFolderProgress {
        files_done: 0,
        files_total: files.len(),
        bytes_done: 0,
    });
    let progress = &progress;
    let report = move || {
        if let Some(on_progress) = on_progress {
            let snapshot = *progress.lock();
            on_progress(snapshot);
        }
    };
    let mut missing: Vec<DriveTreeFile> = Vec::new();
    for file in &files {
        let target = dest.join(&file.path);
        if !inside(dest, &target) {
            return Err(permanent(format!(
                "unsafe path in the Drive folder: {}",
                file.path
            )));
        }
        let there = tokio::fs::metadata(&target).await.ok();
        if there.is_some_and(|st| st.is_file()) {
            progress.lock().files_done += 1;
        } else {
            missing.push(file.clone());
        }
    }
    let already = progress.lock().files_done;
    if already > 0 {
        deps.log.info(format!(
            "Drive folder: {already} file(s) already downloaded, resuming"
        ));
    }
    report();
    let downloaded = missing.len();
    let made: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());
    let made = &made;
    pool(
        missing,
        o.concurrency,
        move |file: DriveTreeFile| async move {
            let target = dest.join(&file.path);
            if let Some(parent) = target.parent() {
                if !made.lock().contains(parent) {
                    tokio::fs::create_dir_all(parent).await?;
                    made.lock().insert(parent.to_path_buf());
                }
            }
            let on_bytes = move |n: i64| {
                progress.lock().bytes_done += n;
                report();
            };
            download_one(&file, &target, deps, o.attempts, &on_bytes).await?;
            progress.lock().files_done += 1;
            report();
            Ok(())
        },
        deps.signal.as_ref(),
    )
    .await?;
    deps.log.info(format!(
        "Drive folder {}: {} file(s), {downloaded} downloaded",
        source.folder_id,
        files.len()
    ));
    Ok(DownloadDriveFolderResult {
        files: files.len(),
        downloaded,
    })
}
