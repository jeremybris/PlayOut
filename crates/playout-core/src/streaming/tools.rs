//! The streaming helper programs (Sunshine on a host, Moonlight on a client) are GPL-3 programs of their own: PlayOut
//! never ships them, it downloads the official portable zip from the project's GitHub release the first time it needs
//! one, checks it against a SHA-256 and extracts it into `root/<tag>/`. A pinned tag and hash are used: both projects
//! change their CLI and API between releases, and a pinned hash means a replaced release asset is refused.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::achievements::gog::js::encode_uri_component;
use crate::emulator_setup::download::{Fetch, FetchMethod, FetchRequest, FetchResponse, Headers};
use crate::logger::Logger;
use crate::util::fs::{list_dir, read_json, rename_retry, RenameRetryOptions, RM_RETRY};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;
use crate::util::zip::{extract_zip, ZipOptions};

const API: &str = "https://api.github.com/repos";
const USER_AGENT: &str = "PlayOut (+https://github.com/jeremybris/PlayOut)";
const API_TIMEOUT_MS: u64 = 60_000;
const DOWNLOAD_TIMEOUT_MS: u64 = 30 * 60_000;
pub const INSTALLED_MARKER: &str = "installed.json";

/// A tool PlayOut knows how to fetch: its repository, asset and (pinned) release.
#[derive(Debug, Clone)]
pub struct GithubToolSpec {
    /// 'owner/name'.
    pub repo: String,
    /// Picks the release asset by name.
    pub asset_pattern: Regex,
    /// Take this release instead of the latest one.
    pub pinned_tag: Option<String>,
    /// The asset's name in the pinned release: used to download it directly when the GitHub API is unreachable.
    pub pinned_asset: Option<String>,
    /// Lowercase hex; when set it wins over the API's digest (and a different digest is refused).
    pub expected_sha256: Option<String>,
}

/// Sunshine's portable ("lite") build: runs as the user from any folder, no service and no admin.
pub static SUNSHINE_TOOL: LazyLock<GithubToolSpec> = LazyLock::new(|| GithubToolSpec {
    repo: "LizardByte/Sunshine".to_string(),
    asset_pattern: Regex::new(r"(?i)^Sunshine-Windows-AMD64-lite\.zip$").expect("static regex"),
    pinned_tag: Some("v2026.914.233613".to_string()),
    pinned_asset: Some("Sunshine-Windows-AMD64-lite.zip".to_string()),
    expected_sha256: Some(
        "233008e46f4c0e501a586cbfd6c4fd4a4c0d414a0b5fc7f13c070eb92ec3824b".to_string(),
    ),
});

/// Moonlight-qt's portable build (settings next to the exe when a portable.dat is in its working folder).
pub static MOONLIGHT_TOOL: LazyLock<GithubToolSpec> = LazyLock::new(|| GithubToolSpec {
    repo: "moonlight-stream/moonlight-qt".to_string(),
    asset_pattern: Regex::new(r"(?i)^MoonlightPortable-x64-.*\.zip$").expect("static regex"),
    pinned_tag: Some("v6.2.0".to_string()),
    pinned_asset: Some("MoonlightPortable-x64-6.2.0.zip".to_string()),
    expected_sha256: Some(
        "6f91d268b41ed5ca8066d9d7578dc403b8db190991ff48f00b1700465f8f7ebf".to_string(),
    ),
});

/// Bytes downloaded so far and the total, 0 when the size is unknown.
pub type OnToolProgress = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// What [`ensure_github_tool`] needs (TS: `GithubToolOptions extends GithubToolSpec`; here the tool is `spec`).
#[derive(Clone)]
pub struct GithubToolOptions {
    pub spec: GithubToolSpec,
    /// The tool's own folder (e.g. userData/streaming/sunshine/app): releases go in `<root>/<tag>/`.
    pub root: PathBuf,
    /// The HTTP seam. Default: `reqwest`.
    pub fetch: Option<Fetch>,
    /// Bytes downloaded so far; the total is 0 when the size is unknown.
    pub on_progress: Option<OnToolProgress>,
    pub log: Logger,
    /// A file the release must still hold (the tool's exe). An installed release without it is downloaded again:
    /// Windows Defender quarantines streaming hosts now and then, and the marker alone would keep that gap for good.
    pub required_file: Option<String>,
}

/// `root/installed.json`, plus where the release was extracted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstalledTool {
    pub tag: String,
    pub asset: String,
    pub sha256: String,
    pub installed_at: String,
    /// `root/<tag>`.
    pub dir: PathBuf,
}

/// The parts of a GitHub release asset that are read.
#[derive(Debug, Clone, Default, PartialEq)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
    digest: Option<String>,
}

impl ReleaseAsset {
    fn from_value(value: &Value) -> Option<Self> {
        let text = |field: &str| value.get(field).and_then(Value::as_str).map(str::to_string);
        Some(ReleaseAsset {
            name: text("name")?,
            browser_download_url: text("browser_download_url").unwrap_or_default(),
            size: value.get("size").and_then(Value::as_u64),
            digest: text("digest"),
        })
    }
}

/// A tag used as a folder name (`/^[\w.-]+$/`): refuse anything that could leave `root`.
fn safe_tag(tag: &str) -> anyhow::Result<&str> {
    let plain = !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !plain || tag == "." || tag == ".." {
        bail!("unusable release tag {tag}");
    }
    Ok(tag)
}

/// The installed release (its folder still there), or None.
pub async fn read_installed_tool(root: impl AsRef<Path>) -> Option<InstalledTool> {
    let root = root.as_ref();
    let marker: Value = read_json(root.join(INSTALLED_MARKER)).await?;
    let text = |field: &str| marker.get(field).and_then(Value::as_str);
    let tag = text("tag")?;
    let dir = root.join(safe_tag(tag).ok()?);
    if !tokio::fs::metadata(&dir).await.ok()?.is_dir() {
        return None;
    }
    Some(InstalledTool {
        tag: tag.to_string(),
        asset: text("asset").unwrap_or_default().to_string(),
        sha256: text("sha256").unwrap_or_default().to_string(),
        installed_at: text("installedAt").unwrap_or_default().to_string(),
        dir,
    })
}

/// The first file called `name` (case-insensitive) under `dir`, breadth first: release zips put their files either at
/// the top or in one folder named after the release, and the exe should be found either way. `max_depth`: how many
/// folders below `dir` are looked in (default 3).
pub async fn find_tool_file(
    dir: impl AsRef<Path>,
    name: &str,
    max_depth: Option<usize>,
) -> Option<PathBuf> {
    let wanted = name.to_lowercase();
    let mut level = vec![dir.as_ref().to_path_buf()];
    for _ in 0..=max_depth.unwrap_or(3) {
        if level.is_empty() {
            break;
        }
        let mut next: Vec<PathBuf> = Vec::new();
        for folder in &level {
            let entries = list_dir(folder).await;
            if let Some(hit) = entries
                .iter()
                .find(|e| e.is_file() && e.name.to_lowercase() == wanted)
            {
                return Some(hit.path.clone());
            }
            next.extend(
                entries
                    .into_iter()
                    .filter(|e| e.is_directory())
                    .map(|e| e.path),
            );
        }
        // As text, like the original (a PathBuf compares part by part).
        next.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        level = next;
    }
    None
}

/// `sha256:<hex>` (GitHub's asset digest) -> hex, or None for another algorithm or none.
pub fn sha256_from_digest(digest: Option<&str>) -> Option<String> {
    let digest = js_trim(digest?);
    let (algorithm, hex) = digest.split_once(':')?;
    let valid = algorithm.eq_ignore_ascii_case("sha256")
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| hex.to_ascii_lowercase())
}

/// Whether an installed release still satisfies the spec (a new pin replaces it).
fn satisfies(installed: &InstalledTool, spec: &GithubToolSpec) -> bool {
    if spec
        .pinned_tag
        .as_ref()
        .is_some_and(|tag| installed.tag != *tag)
    {
        return false;
    }
    if spec
        .expected_sha256
        .as_ref()
        .is_some_and(|sha| installed.sha256 != sha.to_lowercase())
    {
        return false;
    }
    true
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch: up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        // As Node's fetch: a host that does not answer the connection in 10 s fails the request, so a pinned release
        // falls back to the direct download without waiting for the whole lookup timeout.
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
});

/// The real thing: one GET through `reqwest`, redirects followed.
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
        let mut headers = Headers::new();
        for (name, value) in response.headers() {
            headers.append(name.as_str(), &String::from_utf8_lossy(value.as_bytes()));
        }
        Ok(FetchResponse {
            status: response.status().as_u16(),
            url: response.url().to_string(),
            headers,
            body: Some(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map_err(anyhow::Error::from))
                    .boxed(),
            ),
        })
    }
    .boxed()
}

fn get_request(url: &str, accept: Option<&str>) -> FetchRequest {
    let mut headers = IndexMap::new();
    headers.insert("User-Agent".to_string(), USER_AGENT.to_string());
    if let Some(accept) = accept {
        headers.insert("Accept".to_string(), accept.to_string());
    }
    FetchRequest {
        url: url.to_string(),
        method: FetchMethod::Get,
        headers,
    }
}

/// `AbortSignal.timeout(ms)` over a request and the reading of its body.
async fn within<T>(ms: u64, work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    match tokio::time::timeout(Duration::from_millis(ms), work).await {
        Ok(result) => result,
        Err(_) => bail!("The operation was aborted due to timeout"),
    }
}

/// The pattern as the original showed it (`RegExp.source`, without the flags).
fn pattern_source(pattern: &Regex) -> &str {
    let text = pattern.as_str();
    text.strip_prefix("(?i)").unwrap_or(text)
}

/// The release's tag and the asset to download.
async fn resolve_release(
    opts: &GithubToolOptions,
    http: &Fetch,
) -> anyhow::Result<(String, ReleaseAsset)> {
    let spec = &opts.spec;
    let repo = &spec.repo;
    let url = match &spec.pinned_tag {
        Some(tag) => format!("{API}/{repo}/releases/tags/{}", encode_uri_component(tag)),
        None => format!("{API}/{repo}/releases/latest"),
    };
    let lookup = within(API_TIMEOUT_MS, async {
        let mut res = http(get_request(&url, Some("application/vnd.github+json"))).await?;
        if !res.ok() {
            bail!("HTTP {}", res.status);
        }
        let release: Value = serde_json::from_str(&res.text().await?)?;
        Ok(release)
    })
    .await;
    let failure = match lookup {
        Ok(Value::Null) => String::new(),
        Ok(release) => {
            let asset = release
                .get("assets")
                .and_then(Value::as_array)
                .and_then(|assets| {
                    assets
                        .iter()
                        .filter_map(ReleaseAsset::from_value)
                        .find(|a| spec.asset_pattern.is_match(&a.name))
                });
            let Some(asset) = asset else {
                bail!(
                    "the {repo} release has no {} asset",
                    pattern_source(&spec.asset_pattern)
                );
            };
            let tag = release
                .get("tag_name")
                .and_then(Value::as_str)
                .or(spec.pinned_tag.as_deref())
                .unwrap_or("latest");
            return Ok((tag.to_string(), asset));
        }
        Err(err) => err.to_string(),
    };
    // GitHub's API allows 60 anonymous calls an hour per address: a pinned release can still be fetched directly, and
    // the pinned hash keeps that safe.
    if let (Some(tag), Some(asset), Some(_)) =
        (&spec.pinned_tag, &spec.pinned_asset, &spec.expected_sha256)
    {
        opts.log.warn(format!(
            "{repo}: release lookup failed ({failure}); using the pinned download"
        ));
        return Ok((
            tag.clone(),
            ReleaseAsset {
                name: asset.clone(),
                browser_download_url: format!(
                    "https://github.com/{repo}/releases/download/{}/{}",
                    encode_uri_component(tag),
                    encode_uri_component(asset)
                ),
                size: None,
                digest: None,
            },
        ));
    }
    bail!("could not look up the {repo} release ({failure})")
}

/// Download `asset` to `zip`, hashing and counting the bytes on the way: the file's SHA-256.
async fn download(
    opts: &GithubToolOptions,
    http: &Fetch,
    asset: &ReleaseAsset,
    zip: &Path,
) -> anyhow::Result<String> {
    let mut res = http(get_request(&asset.browser_download_url, None)).await?;
    let body = res.body.take().filter(|_| res.ok());
    let Some(mut body) = body else {
        bail!("{}: download failed (HTTP {})", asset.name, res.status);
    };
    // `Number(content-length) || asset.size || 0`.
    let total = res
        .headers
        .get("content-length")
        .and_then(|v| js_trim(&v).parse::<u64>().ok())
        .filter(|size| *size > 0)
        .or(asset.size)
        .unwrap_or(0);
    let mut hash = Sha256::new();
    let mut got: u64 = 0;
    let mut file = tokio::fs::File::create(zip).await?;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        hash.update(&chunk);
        got += chunk.len() as u64;
        if let Some(on_progress) = &opts.on_progress {
            on_progress(got, total);
        }
        file.write_all(&chunk).await?;
    }
    // On disk before it is read again.
    file.flush().await?;
    Ok(hex::encode(hash.finalize()))
}

async fn install(opts: &GithubToolOptions) -> anyhow::Result<InstalledTool> {
    let http: Fetch = opts
        .fetch
        .clone()
        .unwrap_or_else(|| Arc::new(default_fetch));
    let (tag, asset) = resolve_release(opts, &http).await?;
    let tag = safe_tag(&tag)?;
    let api_sha = sha256_from_digest(asset.digest.as_deref());
    let pinned_sha = opts.spec.expected_sha256.as_ref().map(|s| s.to_lowercase());
    if let (Some(pinned), Some(api)) = (&pinned_sha, &api_sha) {
        if pinned != api {
            bail!(
                "{}: GitHub lists a different checksum than the one PlayOut expects",
                asset.name
            );
        }
    }
    // Never run an unverified download: without a pinned hash or GitHub's digest there is nothing to check against.
    let Some(expected) = pinned_sha.or(api_sha) else {
        bail!("{}: no checksum to verify the download against", asset.name);
    };

    let repo = &opts.spec.repo;
    opts.log
        .info(format!("{repo}: downloading {} ({tag})", asset.name));
    tokio::fs::create_dir_all(&opts.root).await?;
    let zip = opts.root.join(format!("{tag}.zip.part"));
    let staging = opts.root.join(format!("{tag}.extracting"));
    let dir = opts.root.join(tag);
    let result: anyhow::Result<InstalledTool> = async {
        let actual = within(DOWNLOAD_TIMEOUT_MS, download(opts, &http, &asset, &zip)).await?;
        if actual != expected {
            bail!(
                "{}: the download is damaged or not the expected file (checksum mismatch)",
                asset.name
            );
        }

        // Extract beside the final folder and rename it in: a half-extracted release is never taken for an installed
        // one.
        rm(&staging, RM_RETRY).await?;
        let written = extract_zip(&zip, &staging, None, ZipOptions::default()).await?;
        rm(&dir, RM_RETRY).await?;
        // Defender scans the freshly extracted .exe/.dll files and holds them open for a moment.
        rename_retry(&staging, &dir, RenameRetryOptions::default()).await?;
        let installed = InstalledTool {
            tag: tag.to_string(),
            asset: asset.name.clone(),
            sha256: actual,
            installed_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            dir: dir.clone(),
        };
        let marker = json!({
            "tag": installed.tag,
            "asset": installed.asset,
            "sha256": installed.sha256,
            "installedAt": installed.installed_at,
        });
        tokio::fs::write(
            opts.root.join(INSTALLED_MARKER),
            serde_json::to_string_pretty(&marker)?,
        )
        .await?;
        opts.log.info(format!(
            "{repo}: {} installed ({} files)",
            asset.name,
            written.len()
        ));
        remove_other_releases(&opts.root, tag).await;
        Ok(installed)
    }
    .await;
    let _ = rm(
        &zip,
        RmOptions {
            force: true,
            ..Default::default()
        },
    )
    .await;
    let _ = rm(&staging, RM_RETRY).await;
    result
}

/// Earlier releases left in `root` after an update. A folder still in use (a running exe) is left for next time.
async fn remove_other_releases(root: &Path, keep: &str) {
    for e in list_dir(root).await {
        if e.is_directory() && e.name != keep {
            let _ = rm(
                &e.path,
                RmOptions {
                    recursive: true,
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        }
    }
}

/// The installed release, or a fresh download of it.
async fn installed_or_download(opts: &GithubToolOptions) -> anyhow::Result<InstalledTool> {
    if let Some(installed) = read_installed_tool(&opts.root).await {
        if satisfies(&installed, &opts.spec) {
            let Some(required) = opts.required_file.as_deref().filter(|f| !f.is_empty()) else {
                return Ok(installed);
            };
            if find_tool_file(&installed.dir, required, None)
                .await
                .is_some()
            {
                return Ok(installed);
            }
            opts.log.warn(format!(
                "{}: {required} is gone from {}; downloading it again",
                opts.spec.repo, installed.tag
            ));
        }
    }
    install(opts).await
}

/// An install everyone who asks for the same root meanwhile shares.
type Job = Shared<BoxFuture<'static, Result<InstalledTool, Arc<anyhow::Error>>>>;

static IN_FLIGHT: LazyLock<Mutex<HashMap<String, Job>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The tool's installed release, downloading, verifying and extracting it first when it is missing or not the pinned
/// one. Single flight per root: callers that ask while a download runs share it (and its progress goes to the first
/// caller's on_progress).
pub async fn ensure_github_tool(opts: GithubToolOptions) -> anyhow::Result<InstalledTool> {
    let key = opts.root.to_string_lossy().to_lowercase();
    let job = {
        let mut in_flight = IN_FLIGHT.lock();
        match in_flight.get(&key) {
            Some(running) => running.clone(),
            None => {
                let task_key = key.clone();
                // Spawned: like a promise, it goes on when its first caller gives up. It cannot remove itself before
                // it is registered, because the lock is held until then.
                let task = crate::main_process::spawn_awaited(async move {
                    let result = crate::main_process::caught(installed_or_download(&opts)).await;
                    IN_FLIGHT.lock().remove(&task_key);
                    result
                });
                let job: Job = async move {
                    match task.await {
                        Ok(result) => result.map_err(Arc::new),
                        Err(err) => Err(Arc::new(err.into())),
                    }
                }
                .boxed()
                .shared();
                in_flight.insert(key, job.clone());
                job
            }
        }
    };
    job.await.map_err(|err| anyhow!("{err}"))
}
