//! Game Format Converter (github.com/Mr-Shizzy/Game-Format-Converter, GPL-3.0): the program that does Settings ›
//! Convert's conversions, with MAME's chdman bundled. It is not part of PlayOut: its official Windows release is
//! downloaded on first use into `<root>\<version>`, unchanged, and run through its command line (`cli`), as a
//! separate program.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::zip::{extract_zip, ZipEntry, ZipOptions};

pub const CONVERTER_REPO: &str = "Mr-Shizzy/Game-Format-Converter";
const USER_AGENT: &str = "PlayOut (+https://github.com/jeremybris/PlayOut)";
const RELEASE_TIMEOUT_MS: u64 = 60_000;
const DOWNLOAD_TIMEOUT_MS: u64 = 30 * 60_000;
const MARKER: &str = "playout-converter.json";
pub const CONVERTER_EXE: &str = "Game Format Converter.exe";
/// The oldest converter Convert works with: 2.1.1 added the ROM tools (N64, SNES, Mega Drive, PC Engine, DS) and
/// Games on Demand to ISO. An older one downloaded before is replaced by the latest release at the next conversion.
pub const MIN_CONVERTER_VERSION: &str = "2.1.1";

fn release_api() -> String {
    format!("https://api.github.com/repos/{CONVERTER_REPO}/releases/latest")
}

/// `Number.parseInt(text, 10) || 0`: leading white space, a sign, then the digits it starts with; 0 for anything else.
fn parse_int_or_zero(text: &str) -> i64 {
    let rest = text.trim_start();
    let (negative, digits) = match rest.strip_prefix('-') {
        Some(after) => (true, after),
        None => (false, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let mut value: i64 = 0;
    for c in digits.chars() {
        let Some(digit) = c.to_digit(10) else {
            break;
        };
        value = value.saturating_mul(10).saturating_add(i64::from(digit));
    }
    if negative {
        -value
    } else {
        value
    }
}

/// Whether version `a` ("2.1.1") is `b` or newer; numeric parts compared in turn, a missing one counting as 0.
pub fn version_at_least(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<i64> { v.split(['.', '-']).map(parse_int_or_zero).collect() };
    let pa = parts(a);
    let pb = parts(b);
    for i in 0..pa.len().max(pb.len()) {
        let d = pa.get(i).copied().unwrap_or(0) - pb.get(i).copied().unwrap_or(0);
        if d != 0 {
            return d > 0;
        }
    }
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConverterInstall {
    pub version: String,
    pub exe: PathBuf,
}

/// A request of the converter's download (the `fetch(url, { headers, signal: AbortSignal.timeout(ms) })` of the
/// original).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConverterRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// The whole exchange, body included, may take this long.
    pub timeout: Duration,
}

/// The answer to a [`ConverterRequest`] (the parts of a Fetch `Response` the download reads).
pub struct ConverterResponse {
    pub status: u16,
    /// The `content-length` header, when it is there and a number.
    pub content_length: Option<u64>,
    pub body: BoxStream<'static, anyhow::Result<Bytes>>,
}

impl ConverterResponse {
    /// `response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// An answer whose whole body is at hand (tests).
    pub fn from_bytes(status: u16, body: Vec<u8>) -> Self {
        let content_length = Some(body.len() as u64);
        ConverterResponse {
            status,
            content_length,
            body: futures::stream::once(async move { Ok(Bytes::from(body)) }).boxed(),
        }
    }
}

/// The HTTP seam (`typeof fetch`): tests answer the release and its download themselves.
pub type ConverterFetch = Arc<
    dyn Fn(ConverterRequest) -> BoxFuture<'static, anyhow::Result<ConverterResponse>> + Send + Sync,
>;

/// The real thing: one GET through `reqwest`.
fn default_fetch(
    request: ConverterRequest,
) -> BoxFuture<'static, anyhow::Result<ConverterResponse>> {
    async move {
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        let client = reqwest::Client::builder().no_proxy().build()?;
        let mut builder = client.get(&request.url).timeout(request.timeout);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let content_length = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(anyhow::Error::from))
            .boxed();
        Ok(ConverterResponse {
            status,
            content_length,
            body,
        })
    }
    .boxed()
}

#[derive(Clone)]
pub struct ConverterToolDeps {
    /// `<userData>\tools\game-format-converter`.
    pub root: PathBuf,
    pub log: Logger,
    pub fetch: Option<ConverterFetch>,
}

/// Told as the download goes: bytes received, and the download's size (0 when unknown).
pub type OnBytes = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Strip the release zip's top folder ("Game Format Converter\…"): the files land in the version folder itself.
pub fn converter_entry_path(name: &str) -> Option<String> {
    let normalized = name.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return parts.first().map(|p| p.to_string());
    }
    Some(parts[1..].join("/"))
}

async fn exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

/// The installed converter, or `None` when it is not downloaded (or its files are gone).
pub async fn installed_converter(root: &Path) -> Option<ConverterInstall> {
    let text = tokio::fs::read(root.join(MARKER)).await.ok()?;
    let marker: Value = serde_json::from_slice(&text).ok()?;
    let version = marker.get("version")?.as_str()?;
    let dir = marker.get("dir")?.as_str()?;
    let exe = root.join(dir).join(CONVERTER_EXE);
    if exists(&exe).await {
        Some(ConverterInstall {
            version: version.to_string(),
            exe,
        })
    } else {
        None
    }
}

/// The converter, downloaded first when it is not there (or older than MIN_CONVERTER_VERSION): the latest release's
/// Windows zip, extracted into its own version folder; the marker is written last, so a broken download is never taken
/// for an installed one, and the older version is removed only once the new one is in place.
pub async fn ensure_converter(
    deps: &ConverterToolDeps,
    on_bytes: Option<OnBytes>,
) -> anyhow::Result<ConverterInstall> {
    let installed = installed_converter(&deps.root).await;
    let Some(installed) = installed else {
        return download_converter(deps, on_bytes).await;
    };
    if version_at_least(&installed.version, MIN_CONVERTER_VERSION) {
        return Ok(installed);
    }
    deps.log.info(format!(
        "Convert: Game Format Converter {} is older than {MIN_CONVERTER_VERSION}; updating",
        installed.version
    ));
    match download_converter(deps, on_bytes).await {
        Ok(updated) => Ok(updated),
        Err(err) => {
            // Offline, or GitHub unreachable: the older converter still does what it did (a newer conversion fails
            // with its own message), and the update is tried again at the next conversion.
            deps.log.warn(format!(
                "Convert: the converter could not be updated: {err}"
            ));
            Ok(installed)
        }
    }
}

/// The whole body of an answer.
async fn read_body(mut body: BoxStream<'static, anyhow::Result<Bytes>>) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

/// `/^[\w.-]+$/`.
fn is_version_text(version: &str) -> bool {
    !version.is_empty()
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// The latest release's Windows zip, downloaded and extracted into its own version folder.
async fn download_converter(
    deps: &ConverterToolDeps,
    on_bytes: Option<OnBytes>,
) -> anyhow::Result<ConverterInstall> {
    let http: ConverterFetch = deps
        .fetch
        .clone()
        .unwrap_or_else(|| Arc::new(default_fetch));
    let res = http(ConverterRequest {
        url: release_api(),
        headers: vec![
            ("User-Agent".to_string(), USER_AGENT.to_string()),
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
        ],
        timeout: Duration::from_millis(RELEASE_TIMEOUT_MS),
    })
    .await?;
    if !res.ok() {
        bail!("GitHub answered {} for the converter's release", res.status);
    }
    let release: Value = serde_json::from_slice(&read_body(res.body).await?)?;
    // (name, browser_download_url, size) of the release's Windows zip: `/-win64\.zip$/i`.
    let asset = release
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|assets| {
            assets.iter().find_map(|a| {
                let name = a.get("name")?.as_str()?;
                if !name.to_lowercase().ends_with("-win64.zip") {
                    return None;
                }
                let url = a
                    .get("browser_download_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let size = a.get("size").and_then(Value::as_f64).unwrap_or(0.0);
                Some((name.to_string(), url.to_string(), size))
            })
        });
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // `.replace(/^v/i, '')`.
    let version = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
        .to_string();
    let Some((asset_name, asset_url, asset_size)) = asset else {
        bail!(t_main("mainConvert.tool.noWindows", None));
    };
    if !is_version_text(&version) {
        bail!(t_main("mainConvert.tool.noWindows", None));
    }
    deps.log.info(format!(
        "Convert: downloading Game Format Converter {version} ({asset_name})"
    ));
    tokio::fs::create_dir_all(&deps.root).await?;
    let zip = deps.root.join(format!("{asset_name}.part"));
    let dir = deps.root.join(&version);

    let result: anyhow::Result<ConverterInstall> = async {
        let download = http(ConverterRequest {
            url: asset_url,
            headers: vec![("User-Agent".to_string(), USER_AGENT.to_string())],
            timeout: Duration::from_millis(DOWNLOAD_TIMEOUT_MS),
        })
        .await?;
        if !download.ok() {
            bail!(t_main(
                "mainConvert.tool.downloadFailed",
                Some(&translate_vars! { "status" => download.status }),
            ));
        }
        // `Number(headers.get('content-length')) || asset.size || 0`.
        let total: u64 = match download.content_length {
            Some(length) if length > 0 => length,
            _ if asset_size > 0.0 => asset_size as u64,
            _ => 0,
        };
        let mut got: u64 = 0;
        let mut body = download.body;
        let mut file = tokio::fs::File::create(&zip).await?;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            got += chunk.len() as u64;
            if let Some(on_bytes) = &on_bytes {
                on_bytes(got, total);
            }
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        remove_all(&dir).await?;
        let map = |entry: &ZipEntry| converter_entry_path(&entry.name);
        extract_zip(&zip, &dir, Some(&map), ZipOptions::default()).await?;
        if !exists(&dir.join(CONVERTER_EXE)).await {
            bail!(t_main(
                "mainConvert.tool.noExe",
                Some(&translate_vars! { "file" => CONVERTER_EXE }),
            ));
        }
        // `JSON.stringify({ version, dir: version })`.
        let marker = serde_json::json!({ "version": version, "dir": version });
        tokio::fs::write(deps.root.join(MARKER), serde_json::to_string(&marker)?).await?;
        // Earlier versions go once the new one is in place.
        // Listed whole before anything is removed, as `readdir` did.
        let mut earlier: Vec<PathBuf> = Vec::new();
        let mut entries = tokio::fs::read_dir(&deps.root).await?;
        while let Some(entry) = entries.next_entry().await? {
            let is_dir = entry.file_type().await.is_ok_and(|kind| kind.is_dir());
            if is_dir && entry.file_name().to_string_lossy() != version.as_str() {
                earlier.push(entry.path());
            }
        }
        for path in &earlier {
            let _ = remove_all(path).await;
        }
        deps.log
            .info(format!("Convert: Game Format Converter {version} is ready"));
        Ok(ConverterInstall {
            version: version.clone(),
            exe: dir.join(CONVERTER_EXE),
        })
    }
    .await;

    if result.is_err() {
        let _ = remove_all(&dir).await;
    }
    // finally: the downloaded zip never stays.
    let _ = remove_file_force(&zip).await;
    result
}

/// `fs.rm(path, { recursive: true, force: true })`: a folder with everything in it, or a file; nothing there is fine.
async fn remove_all(path: &Path) -> std::io::Result<()> {
    let options = RmOptions {
        recursive: true,
        force: true,
        ..RmOptions::default()
    };
    rm(path, options).await
}

/// `fs.rm(path, { force: true })`.
async fn remove_file_force(path: &Path) -> std::io::Result<()> {
    let options = RmOptions {
        force: true,
        ..RmOptions::default()
    };
    rm(path, options).await
}
