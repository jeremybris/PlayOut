// Install sizes of Epic games from Epic's own build manifests (ARCHITECTURE.md §4.11). With the user's Epic sign-in,
// the Launcher's assets API names the current build's manifest on Epic's CDN; the manifest lists every file of the
// install as chunk parts, whose sizes add up to the installed bytes: exact, like steamcmd's depots for Steam.
// Format as read by Legendary (legendary/models/manifest.py, json_manifest.py).

use std::io::Read;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::scrapers::http::{
    http_bytes, http_json, HttpError, HttpOptions, Limiter, RateLimiter, RequestInit,
};
use crate::util::text::is_js_whitespace;

const ASSETS_HOST: &str = "https://launcher-public-service-prod06.ol.epicgames.com";
const MANIFEST_MAGIC: u32 = 0x44be_c00c;
/// The Launcher's own user agent (as Legendary sends it): the assets API and the CDN serve the Launcher.
const LAUNCHER_UA: &str =
    "UELauncher/11.0.1-14907503+++Portal+Release-Live Windows/10.0.19041.1.256.64bit";
/// A manifest bigger than this (uncompressed) is not read: Fortnite's is about 30 MB, a usual game's well under 5.
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;

// The Launcher's own API: a few calls a second, like the Launcher checking a library for updates.
static ASSETS_LIMITER: LazyLock<Arc<RateLimiter>> =
    LazyLock::new(|| Arc::new(RateLimiter::new(4.0, Some(4.0))));
static CDN_LIMITER: LazyLock<Arc<RateLimiter>> =
    LazyLock::new(|| Arc::new(RateLimiter::new(8.0, Some(8.0))));

/// A build's installed bytes; `optional` of them are files with install tags (language packs, high-res textures, ...).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EpicBuildSize {
    pub bytes: i64,
    /// Bytes of tagged files: the Launcher installs some of them by default, so the total is then an upper bound.
    pub optional: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EpicGameRef {
    pub app_name: String,
    pub namespace: String,
    pub catalog_item_id: String,
}

/// Reads the little-endian fields of a manifest body, failing on a read past the end.
struct Reader<'a> {
    pos: usize,
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { pos: 0, buf }
    }

    fn need(&self, n: i64) -> anyhow::Result<usize> {
        if n < 0 || self.pos as i64 + n > self.buf.len() as i64 {
            bail!("truncated manifest");
        }
        Ok(n as usize)
    }

    fn u8(&mut self) -> anyhow::Result<u8> {
        self.need(1)?;
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn u32(&mut self) -> anyhow::Result<u32> {
        self.need(4)?;
        let b = &self.buf[self.pos..self.pos + 4];
        self.pos += 4;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> anyhow::Result<i32> {
        Ok(self.u32()? as i32)
    }

    fn skip(&mut self, n: i64) -> anyhow::Result<()> {
        let n = self.need(n)?;
        self.pos += n;
        Ok(())
    }

    fn seek(&mut self, pos: i64) -> anyhow::Result<()> {
        if pos < 0 || pos > self.buf.len() as i64 {
            bail!("truncated manifest");
        }
        self.pos = pos as usize;
        Ok(())
    }

    /// An Unreal FString, skipped: a negative length counts UTF-16 characters, a positive one bytes (null included).
    fn skip_string(&mut self) -> anyhow::Result<()> {
        let len = i64::from(self.i32()?);
        self.skip(if len < 0 { -len * 2 } else { len })
    }

    /// An Unreal FString's text (install tags are short ASCII).
    fn string(&mut self) -> anyhow::Result<String> {
        let len = i64::from(self.i32()?);
        let bytes = self.need(if len < 0 { -len * 2 } else { len })?;
        let raw = &self.buf[self.pos..self.pos + bytes];
        self.pos += bytes;
        let text: String = if len < 0 {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            // latin1: every byte is the code point of the same number.
            raw.iter().map(|&b| char::from(b)).collect()
        };
        Ok(text.trim_end_matches('\0').to_string())
    }
}

/// JavaScript's `Number(text)` for the three-character pieces of a size blob.
fn js_number(text: &str) -> f64 {
    let t = text.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() {
            return f64::NAN;
        }
        u64::from_str_radix(digits, radix).map_or(f64::NAN, |n| n as f64)
    };
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return radix(hex, 16);
    }
    if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return radix(oct, 8);
    }
    if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return radix(bin, 2);
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's parser also takes "inf", "nan" and the like, which Number() does not.
    if !t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// Legendary's blob_to_num: every 3 decimal digits are one byte, least significant first.
pub fn blob_to_number(blob: &str) -> f64 {
    // JS string positions are UTF-16 code units.
    let units: Vec<u16> = blob.encode_utf16().collect();
    let mut n = 0.0_f64;
    let mut factor = 1.0_f64;
    let mut i = 0;
    while i + 3 <= units.len() {
        n += js_number(&String::from_utf16_lossy(&units[i..i + 3])) * factor;
        factor *= 256.0;
        i += 3;
    }
    n
}

/// JavaScript truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A byte count that was added up as a JS number (NaN, like 0, is "no size").
fn whole_bytes(n: f64) -> i64 {
    if n.is_finite() && n > 0.0 {
        n as i64
    } else {
        0
    }
}

fn json_manifest_size(text: &str) -> anyhow::Result<Option<EpicBuildSize>> {
    let data: Value = serde_json::from_str(text)?;
    let Some(files) = data.get("FileManifestList").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut bytes = 0.0_f64;
    let mut optional = 0.0_f64;
    for file in files {
        // PORT-NOTE: where the TS ran into a TypeError on a list entry of the wrong shape (a null file, parts that
        // are no list), this fails with a worded error: the body is refused either way.
        if file.is_null() {
            bail!("bad manifest file entry");
        }
        let mut size = 0.0_f64;
        match file.get("FileChunkParts") {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(Value::Array(parts)) => {
                for part in parts {
                    if part.is_null() {
                        bail!("bad manifest chunk part");
                    }
                    if let Some(blob) = part.get("Size").and_then(Value::as_str) {
                        size += blob_to_number(blob);
                    }
                }
            }
            Some(_) => bail!("bad manifest chunk parts"),
        }
        bytes += size;
        match file.get("InstallTags") {
            None | Some(Value::Null) => {}
            Some(Value::Array(tags)) => {
                if tags.iter().any(js_truthy) {
                    optional += size;
                }
            }
            Some(_) => bail!("bad manifest install tags"),
        }
    }
    Ok(Some(EpicBuildSize {
        bytes: whole_bytes(bytes),
        optional: whole_bytes(optional),
    }))
}

/// The body of a binary manifest after its header, inflated and checked against the header's SHA-1.
fn binary_body(buf: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut r = Reader::new(buf);
    r.u32()?; // magic
    let header_size = r.u32()? as usize;
    let size_uncompressed = u64::from(r.u32()?);
    let size_compressed = r.u32()? as usize;
    r.skip(20)?;
    let sha = &buf[16..36];
    let stored_as = r.u8()?;
    if header_size < 37 || header_size > buf.len() {
        bail!("bad manifest header");
    }
    if size_uncompressed > MAX_MANIFEST_BYTES {
        bail!("manifest too big");
    }
    let raw = &buf[header_size..];
    if stored_as & 1 == 0 {
        return Ok(raw.to_vec());
    }
    let end = if size_compressed == 0 {
        raw.len()
    } else {
        size_compressed.min(raw.len())
    };
    let mut body = Vec::new();
    // One byte past the limit tells a body that is too long from one that just fits (zlib's maxOutputLength).
    flate2::read::ZlibDecoder::new(&raw[..end])
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|err| anyhow!("manifest body: {err}"))?;
    if body.len() as u64 > MAX_MANIFEST_BYTES {
        bail!("manifest too big");
    }
    if Sha1::digest(&body).as_slice() != sha {
        bail!("manifest hash mismatch");
    }
    Ok(body)
}

/// The UTF-8 text of a body without a leading BOM (invalid sequences replaced, as `Buffer.toString('utf8')` does).
fn utf8_text(buf: &[u8]) -> String {
    let text = String::from_utf8_lossy(buf);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
}

/// The installed bytes a build manifest describes: the sizes of every file's chunk parts added up (and how many of
/// them are tagged, optional files). Binary and JSON manifests both; an encrypted one (newer builds of some games)
/// hides only its file names, so it is read the same. Throws on a body that is not a manifest.
pub fn parse_epic_manifest_size(buf: &[u8]) -> anyhow::Result<EpicBuildSize> {
    if buf.len() >= 4 && u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) == MANIFEST_MAGIC {
        let body = binary_body(buf)?;
        let mut r = Reader::new(&body);
        // ManifestMeta and the chunk data list each start with their own size (counting the size field itself).
        let meta_size = i64::from(r.u32()?);
        r.seek(meta_size)?;
        let cdl_start = r.pos as i64;
        let cdl_size = i64::from(r.u32()?);
        r.seek(cdl_start + cdl_size)?;
        // The file manifest list: names, link targets, hashes, flags and install tags, then each file's chunk parts.
        let fml_start = r.pos as i64;
        let fml_size = i64::from(r.u32()?);
        let fml_version = r.u8()?;
        let count = i64::from(r.u32()?);
        if count > body.len() as i64 {
            bail!("bad file count");
        }
        for _ in 0..count {
            r.skip_string()?;
        }
        for _ in 0..count {
            r.skip_string()?;
        }
        r.skip(count * 20)?;
        r.skip(count)?;
        let mut tagged: Vec<bool> = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let tags = r.u32()?;
            // An empty tag is no tag (the base install).
            let mut any = false;
            for _ in 0..tags {
                if !r.string()?.is_empty() {
                    any = true;
                }
            }
            tagged.push(any);
        }
        let mut total: i64 = 0;
        let mut optional: i64 = 0;
        for is_tagged in &tagged {
            let parts = r.u32()?;
            let mut size: i64 = 0;
            for _ in 0..parts {
                let start = r.pos as i64;
                let struct_size = i64::from(r.u32()?);
                r.skip(16 + 4)?; // chunk guid, offset in the chunk
                size += i64::from(r.u32()?);
                if struct_size < 28 {
                    bail!("bad chunk part");
                }
                r.seek(start + struct_size)?;
            }
            total += size;
            if *is_tagged {
                optional += size;
            }
        }
        // The list must end where its size says (after the MD5s and MIME types of version 1, the SHA-256s of version
        // 2): a layout read wrong is refused instead of giving a wrong size.
        if fml_version >= 1 {
            for _ in 0..count {
                if r.u32()? != 0 {
                    r.skip(16)?;
                }
            }
            for _ in 0..count {
                r.skip_string()?;
            }
        }
        if fml_version >= 2 {
            r.skip(count * 32)?;
        }
        if fml_version <= 2 && r.pos as i64 != fml_start + fml_size {
            bail!("bad file list");
        }
        return Ok(EpicBuildSize {
            bytes: total,
            optional,
        });
    }
    let text = utf8_text(buf);
    if text.trim_start_matches(is_js_whitespace).starts_with('{') {
        if let Some(size) = json_manifest_size(&text)? {
            return Ok(size);
        }
    }
    bail!("not an Epic manifest")
}

/// JS `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded as UTF-8.
fn encode_uri_component(text: &str) -> String {
    const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    percent_encoding::utf8_percent_encode(text, KEEP).to_string()
}

/// The text a JS template string gives for a truthy JSON value (`${p.name}`); `None` for a falsy one.
fn js_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if !js_truthy(value) {
        return None;
    }
    Some(match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// The status of a failed request when the failure is an HttpError.
fn http_status(err: &anyhow::Error) -> Option<i64> {
    err.downcast_ref::<HttpError>().map(|e| e.status as i64)
}

/// `{ headers }` of a request.
fn with_headers(headers: Vec<(&str, String)>) -> RequestInit {
    RequestInit {
        headers: headers
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
        ..Default::default()
    }
}

/// The current Windows build's manifest URLs (CDN mirrors, any one will do) and the manifest's SHA-1.
struct ManifestUrls {
    urls: Vec<String>,
    hash: Option<String>,
}

async fn manifest_urls(
    access_token: &str,
    game: &EpicGameRef,
) -> anyhow::Result<Option<ManifestUrls>> {
    let url = format!(
        "{ASSETS_HOST}/launcher/api/public/assets/v2/platform/Windows/namespace/{}/catalogItem/{}/app/{}/label/Live",
        encode_uri_component(&game.namespace),
        encode_uri_component(&game.catalog_item_id),
        encode_uri_component(&game.app_name)
    );
    let answer = http_json::<Value>(
        &url,
        with_headers(vec![
            ("Authorization", format!("bearer {access_token}")),
            ("User-Agent", LAUNCHER_UA.to_string()),
        ]),
        // Inside the size scan's budget for Epic: two tries of 10 s.
        HttpOptions {
            limiter: Some(Arc::clone(&*ASSETS_LIMITER) as Arc<dyn Limiter>),
            retries: Some(1),
            timeout_ms: Some(10_000),
            ..Default::default()
        },
    )
    .await
    .map_err(anyhow::Error::from);
    let data = match answer {
        Ok(data) => data,
        Err(err) => {
            // No Windows build for this app (a Mac-only item, an add-on, a game withdrawn from the store): no size
            // here. Any other refusal (403 included: a firewall, a missing permission) throws, so it is asked again
            // later.
            if http_status(&err) == Some(404) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let element = data
        .get("elements")
        .and_then(Value::as_array)
        .and_then(|elements| elements.first());
    let mut urls: Vec<String> = Vec::new();
    let manifests = element
        .and_then(|e| e.get("manifests"))
        .and_then(Value::as_array);
    for m in manifests.into_iter().flatten() {
        let Some(uri) = js_text(m.get("uri")) else {
            continue;
        };
        let params = m
            .get("queryParams")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let name = js_text(p.get("name"))?;
                // `p.value ?? ''`: only a missing or null value is the empty text.
                let value = match p.get("value") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                Some(format!("{name}={value}"))
            })
            .collect::<Vec<_>>()
            .join("&");
        urls.push(if params.is_empty() {
            uri
        } else {
            format!("{uri}?{params}")
        });
    }
    if urls.is_empty() {
        return Ok(None);
    }
    let hash = element
        .and_then(|e| e.get("hash"))
        .and_then(Value::as_str)
        .filter(|hash| !hash.is_empty())
        .map(str::to_string);
    Ok(Some(ManifestUrls { urls, hash }))
}

static URL_IN_PARENS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\(https?:[^)]*\)").expect("static regex"));

/// `new URL(url).host`: the host name, with the port when it is not the scheme's own.
fn url_host(url: &str) -> anyhow::Result<String> {
    let parsed = url::Url::parse(url).map_err(|_| anyhow!("Invalid URL"))?;
    let host = parsed.host_str().unwrap_or_default();
    Ok(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// One mirror's manifest, checked against the assets API's hash and added up.
async fn mirror_size(url: &str, hash: Option<&str>) -> anyhow::Result<Option<EpicBuildSize>> {
    // The CDN's own signed address: no sign-in sent there.
    let answer = http_bytes(
        url,
        with_headers(vec![("User-Agent", LAUNCHER_UA.to_string())]),
        // One try per mirror, well inside the size scan's minute per game; the next mirror is the retry.
        HttpOptions {
            limiter: Some(Arc::clone(&*CDN_LIMITER) as Arc<dyn Limiter>),
            retries: Some(0),
            timeout_ms: Some(15_000),
            ..Default::default()
        },
    )
    .await
    .map_err(anyhow::Error::from)?;
    let data: &[u8] = answer.data.as_ref();
    if let Some(hash) = hash {
        if hex::encode(Sha1::digest(data)) != hash.to_lowercase() {
            bail!("manifest does not match its hash");
        }
    }
    let size = parse_epic_manifest_size(data)?;
    Ok(if size.bytes != 0 { Some(size) } else { None })
}

/// What the Epic Games Launcher would install for this game on Windows, from its current build manifest; `None`
/// when Epic has no Windows build of it. Throws when Epic or its CDN cannot be reached, or an HttpError with status
/// 401 when the token is refused.
pub async fn epic_install_size(
    access_token: &str,
    game: &EpicGameRef,
) -> anyhow::Result<Option<EpicBuildSize>> {
    let Some(found) = manifest_urls(access_token, game).await? else {
        return Ok(None);
    };
    let mut last_error: Option<anyhow::Error> = None;
    // Two mirrors at most: the size scan's budget for Epic leaves no room for more.
    for url in found.urls.iter().take(2) {
        match mirror_size(url, found.hash.as_deref()).await {
            Ok(size) => return Ok(size),
            Err(err) => {
                // The CDN address is signed: the error names its host and status only, so no log line carries the
                // signature.
                let host = url_host(url)?;
                let what = match err.downcast_ref::<HttpError>() {
                    Some(http) => {
                        if http.status as i64 != 0 {
                            format!("HTTP {}", http.status)
                        } else {
                            URL_IN_PARENS
                                .replace_all(&http.to_string(), "")
                                .into_owned()
                        }
                    }
                    None => err.to_string(),
                };
                last_error = Some(anyhow!("manifest from {host}: {what}"));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("no manifest address")))
}
