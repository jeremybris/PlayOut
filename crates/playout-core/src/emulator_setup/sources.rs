//! Resolves an emulator's SourceSpec to the files to download (the newest stable Windows x64 build). Every error
//! names the source it came from.

use std::cmp::Ordering;
use std::future::Future;
use std::sync::LazyLock;

use anyhow::anyhow;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::download::{fetch_json, fetch_text, AbortError, HttpDeps};
use super::types::{ResolvedDownload, SourceSpec};
use super::update_sources::resolve_update_source;

const GITHUB_API: &str = "https://api.github.com/repos";
const DOLPHIN_UPDATE: &str = "https://dolphin-emu.org/update/latest/beta/";
const RETROARCH_STABLE: &str = "https://buildbot.libretro.com/stable/";
const SCUMMVM_RELEASE: &str = "https://api.github.com/repos/scummvm/scummvm/releases/latest";

/// A field read as the original read it: a value of another type than expected counts as missing (the TypeScript
/// cast the parsed JSON unchecked, and only looked at what it used).
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseAsset {
    #[serde(default, deserialize_with = "lenient")]
    pub name: String,
    #[serde(default, deserialize_with = "lenient")]
    pub browser_download_url: String,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub size: Option<f64>,
    /// GitHub only: 'sha256:<hex>'.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub digest: Option<String>,
    /// What else the host said of the file (GitHub: `updated_at`, `id`, ...).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Release {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub tag_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub assets: Option<Vec<ReleaseAsset>>,
    /// What else the host said of the release (GitHub: `published_at`, `draft`, ...).
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

static DIGEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^sha256:([0-9a-f]{64})$").expect("digest pattern"));

/// `sha256:<hex>` -> lower-case hex, or None.
pub fn digest_hex(digest: Option<&str>) -> Option<String> {
    let captures = DIGEST.captures(digest.unwrap_or("").trim())?;
    Some(captures[1].to_lowercase())
}

/// Runs `f`, prefixing its error with the source's name.
pub async fn named<T, F, Fut>(source: &str, f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    match f().await {
        Ok(value) => Ok(value),
        Err(err) => {
            let message = format!("{source}: {err}");
            // A cancellation stays one (the original kept the error's name, 'AbortError').
            if err.downcast_ref::<AbortError>().is_some() {
                Err(anyhow::Error::new(AbortError).context(message))
            } else {
                Err(anyhow!(message))
            }
        }
    }
}

/// `asset.source`: the pattern as the original wrote it, for messages. The catalog's patterns carry the JS `i` flag as
/// a leading `(?i)` and spell `\d` and `\w` out as their ASCII sets.
pub(crate) fn js_source(asset: &Regex) -> String {
    let pattern = asset.as_str();
    pattern
        .strip_prefix("(?i)")
        .unwrap_or(pattern)
        .replace("[0-9]", r"\d")
        .replace("[A-Za-z0-9_]", r"\w")
        .replace("[0-9", r"[\d")
        .replace("[A-Za-z0-9_", r"[\w")
}

/// The release's first asset whose name matches.
pub fn pick_asset(
    release: &Release,
    asset: &Regex,
    what: &str,
) -> anyhow::Result<ResolvedDownload> {
    let found = release
        .assets
        .as_ref()
        .and_then(|assets| assets.iter().find(|a| asset.is_match(&a.name)));
    let tag = release.tag_name.as_deref().filter(|t| !t.is_empty());
    let Some(found) = found else {
        return Err(anyhow!(
            "the latest release{} of {what} has no file matching {}",
            tag.map(|t| format!(" ({t})")).unwrap_or_default(),
            js_source(asset)
        ));
    };
    let version = tag
        .or(release.name.as_deref().filter(|n| !n.is_empty()))
        .unwrap_or("latest");
    Ok(ResolvedDownload {
        version: version.to_string(),
        url: found.browser_download_url.clone(),
        file_name: found.name.clone(),
        sha256: digest_hex(found.digest.as_deref()),
        size: found
            .size
            .filter(|size| *size > 0.0)
            .map(|size| size as u64),
    })
}

async fn github(
    repo: &str,
    asset: &Regex,
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    named(&format!("GitHub release of {repo}"), || async {
        let release: Release =
            fetch_json(&format!("{GITHUB_API}/{repo}/releases/latest"), deps, None).await?;
        Ok(vec![pick_asset(&release, asset, repo)?])
    })
    .await
}

async fn forgejo(
    api: &str,
    asset: &Regex,
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    named(&format!("release lookup {api}"), || async {
        let release: Release = fetch_json(api, deps, None).await?;
        let d = pick_asset(&release, asset, api)?;
        // Forgejo publishes no digest.
        Ok(vec![ResolvedDownload { sha256: None, ..d }])
    })
    .await
}

/// Every string anywhere in `value`.
pub fn strings(value: &Value) -> Vec<&str> {
    fn collect<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(s) => out.push(s),
            Value::Array(items) => {
                for v in items {
                    collect(v, out);
                }
            }
            Value::Object(map) => {
                for v in map.values() {
                    collect(v, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(value, &mut out);
    out
}

/// `artifacts.find((a) => a.system === 'Windows x64')?.url` of Dolphin's update JSON, when it is a string.
pub(crate) fn dolphin_windows_url(info: &Value) -> Option<&str> {
    info.get("artifacts")?
        .as_array()?
        .iter()
        .find(|a| a.get("system").and_then(Value::as_str) == Some("Windows x64"))?
        .get("url")?
        .as_str()
}

/// `text.split('/').pop()`.
pub(crate) fn last_segment(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or("")
}

static DOLPHIN_ANY_7Z: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https://\S+-x64\.7z$").expect("dolphin url pattern"));
static DOLPHIN_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)dolphin-([^/]+)-x64\.7z$").expect("dolphin version pattern"));

async fn dolphin(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("Dolphin update service", || async {
        let info: Value = fetch_json(DOLPHIN_UPDATE, deps, None).await?;
        let mut url = dolphin_windows_url(&info).filter(|u| !u.is_empty());
        // Tolerate a changed shape: any https URL of a Windows x64 7z.
        if url.is_none() {
            url = strings(&info)
                .into_iter()
                .find(|s| DOLPHIN_ANY_7Z.is_match(s));
        }
        let Some(url) = url else {
            return Err(anyhow!("no Windows x64 build is listed"));
        };
        let file_name = match last_segment(url) {
            "" => "dolphin-x64.7z",
            name => name,
        };
        let version = info
            .get("shortrev")
            .and_then(Value::as_str)
            .filter(|rev| !rev.is_empty())
            .or_else(|| {
                DOLPHIN_VERSION
                    .captures(url)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str())
            })
            .unwrap_or("latest");
        Ok(vec![ResolvedDownload {
            version: version.to_string(),
            url: url.to_string(),
            file_name: file_name.to_string(),
            sha256: None,
            size: None,
        }])
    })
    .await
}

/// Compares dotted numeric versions.
fn compare_versions(a: &str, b: &str) -> Ordering {
    // The parts are runs of digits (stable_versions' pattern), so `Number(part)` is a plain parse.
    let parts = |v: &str| -> Vec<f64> {
        v.split('.')
            .map(|n| n.parse::<f64>().unwrap_or(f64::NAN))
            .collect()
    };
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let d = pa.get(i).copied().unwrap_or(0.0) - pb.get(i).copied().unwrap_or(0.0);
        if d < 0.0 {
            return Ordering::Less;
        }
        if d > 0.0 {
            return Ordering::Greater;
        }
    }
    Ordering::Equal
}

static STABLE_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="(?:[^"]*/)?([0-9]+\.[0-9]+\.[0-9]+)/""#).expect("stable folder pattern")
});

/// The x.y.z folder versions an index page links to (absolute, relative or full URLs).
pub fn stable_versions(html: &str) -> Vec<String> {
    let mut found: IndexSet<String> = IndexSet::new();
    for m in STABLE_FOLDER.captures_iter(html) {
        found.insert(m[1].to_string());
    }
    let mut versions: Vec<String> = found.into_iter().collect();
    versions.sort_by(|a, b| compare_versions(a, b));
    versions
}

async fn retroarch(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("libretro buildbot (RetroArch stable)", || async {
        let versions = stable_versions(&fetch_text(RETROARCH_STABLE, deps).await?);
        let Some(version) = versions.last() else {
            return Err(anyhow!("no stable version folder was found"));
        };
        let base = format!("{RETROARCH_STABLE}{version}/windows/x86_64/");
        Ok(vec![
            ResolvedDownload {
                version: version.clone(),
                url: format!("{base}RetroArch.7z"),
                file_name: "RetroArch.7z".to_string(),
                sha256: None,
                size: None,
            },
            ResolvedDownload {
                version: version.clone(),
                url: format!("{base}RetroArch_cores.7z"),
                file_name: "RetroArch_cores.7z".to_string(),
                sha256: None,
                size: None,
            },
        ])
    })
    .await
}

static SCUMMVM_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").expect("scummvm tag pattern"));
/// `/\b([0-9a-f]{64})\b/i`.
pub(crate) static SHA256_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)([0-9a-f]{64})(?-u:\b)").expect("sha256 pattern"));

async fn scummvm(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("ScummVM release", || async {
        let release: Release = fetch_json(SCUMMVM_RELEASE, deps, None).await?;
        let tag = release.tag_name.as_deref().unwrap_or("");
        let version = tag
            .strip_prefix('v')
            .or_else(|| tag.strip_prefix('V'))
            .unwrap_or(tag);
        if !SCUMMVM_TAG.is_match(version) {
            return Err(anyhow!("the latest release has no usable tag"));
        }
        let file_name = format!("scummvm-{version}-win32-x86_64.zip");
        let url = format!("https://downloads.scummvm.org/frs/scummvm/{version}/{file_name}");
        let sha256 = match fetch_text(&format!("{url}.sha256"), deps).await {
            Ok(text) => SHA256_WORD.captures(&text).map(|c| c[1].to_lowercase()),
            Err(err) => {
                if deps.signal.as_ref().is_some_and(|s| s.is_cancelled()) {
                    return Err(err);
                }
                deps.log.warn(format!(
                    "ScummVM {version}: no checksum file ({err}); downloading unverified"
                ));
                None
            }
        };
        Ok(vec![ResolvedDownload {
            version: version.to_string(),
            url,
            file_name,
            sha256,
            size: None,
        }])
    })
    .await
}

/// The files to download for an emulator's source (RetroArch: the frontend and its cores).
pub async fn resolve_source(
    spec: &SourceSpec,
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    match spec {
        SourceSpec::Github { repo, asset } => github(repo, asset, deps).await,
        SourceSpec::Forgejo { api, asset } => forgejo(api, asset, deps).await,
        SourceSpec::Dolphin => dolphin(deps).await,
        SourceSpec::Retroarch => retroarch(deps).await,
        SourceSpec::Scummvm => scummvm(deps).await,
        SourceSpec::Fixed {
            url,
            version,
            sha256,
            file_name,
        } => Ok(vec![ResolvedDownload {
            version: version.clone(),
            url: url.clone(),
            file_name: file_name.clone(),
            sha256: Some(sha256.to_lowercase()),
            size: None,
        }]),
        // Not an archive: the service downloads the folder itself (drive_folder.rs).
        SourceSpec::DriveFolder { folder_id, .. } => Err(anyhow!(
            "Drive folder {folder_id} is downloaded as a folder, not as files"
        )),
        // Update all emulators' channels (nightly / dev builds).
        _ => resolve_update_source(spec, deps).await,
    }
}
