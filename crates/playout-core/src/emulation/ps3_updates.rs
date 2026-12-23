// PS3 game updates: the list Sony's update server keeps for a game (the same one a PS3 asks for, and that
// PS3GameUpdateDownloader shows), the update packages (PKG) downloaded and checked against their SHA-1, and their
// install through RPCS3 (`rpcs3.exe --headless --installpkg <pkg>`), which unpacks them into the dev_hdd0 it uses
// (Emulation\Updates and DLC\PS3\dev_hdd0, ps3_hdd).

use std::cmp::Ordering;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt, TryStreamExt};
use indexmap::IndexMap;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::sfo::sfo_file_string;
use crate::i18n::t_main;

// The certificate check of the update list request (a submodule of this file, kept beside it).
#[path = "ps3_updates_tls.rs"]
mod tls;

/// Sony's root certificate for its PS3 update server (SCEI DNAS Root 05, SHA-256
/// 51:D5:A7:83:3F:67:F1:D1:C6:21:2F:75:99:7E:4B:83:DA:DA:0F:79:10:BA:4B:5A:3F:A4:E9:B7:B9:BC:82:7C). The server's
/// certificate chains to it, not to a public authority, so the update list is fetched trusting it, and only it, for
/// that one host; nothing else about the connection is relaxed.
pub const SONY_UPDATE_CA: &str = "-----BEGIN CERTIFICATE-----
MIID0jCCArqgAwIBAgIBADANBgkqhkiG9w0BAQUFADBUMQswCQYDVQQGEwJKUDEp
MCcGA1UEChMgU29ueSBDb21wdXRlciBFbnRlcnRhaW5tZW50IEluYy4xGjAYBgNV
BAMTEVNDRUkgRE5BUyBSb290IDA1MB4XDTA0MDcxMjA5MDExOVoXDTM3MTIwNjA5
MDExOVowVDELMAkGA1UEBhMCSlAxKTAnBgNVBAoTIFNvbnkgQ29tcHV0ZXIgRW50
ZXJ0YWlubWVudCBJbmMuMRowGAYDVQQDExFTQ0VJIEROQVMgUm9vdCAwNTCCASIw
DQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBANmPeza8PwCqlI7esOGIkoSESnIN
g72ZD3Ut63jy7SdothPIvGBqVZWYkIpqJYJd1I4Nh//IpXQCQL0PnJLrh9BBeowq
Muf5NNq3Us80Ihiu9CvNEAEO18g3OFV1TYdSwQ5zUsk33OUeI7h4aBPDVcZXYeHt
dbPLqe4K8igian5prrAD5S6h28t8aAm+qMWRo+bW25B/841XwDGBP7/IxZv8Yoio
rCo80CVYe6lGoU08eeqQiaHI5zAF281DWZSoVfLjJUEWmEnxqr8aOhszRGePi+Ei
7UQjHDuZX9rLhDI1zAND+BA259tn/iwOqVXe20OccJllHJcG4Ecmd98f5qMCAwEA
AaOBrjCBqzAdBgNVHQ4EFgQUxlahM1tPzoN3YgVEhm0gV7Wv2twwfAYDVR0jBHUw
c4AUxlahM1tPzoN3YgVEhm0gV7Wv2tyhWKRWMFQxCzAJBgNVBAYTAkpQMSkwJwYD
VQQKEyBTb255IENvbXB1dGVyIEVudGVydGFpbm1lbnQgSW5jLjEaMBgGA1UEAxMR
U0NFSSBETkFTIFJvb3QgMDWCAQAwDAYDVR0TBAUwAwEB/zANBgkqhkiG9w0BAQUF
AAOCAQEACZPihjwXA27wJ03tEKcHAeFLi8aBw2ysH4GwuH1dWb3UpuznWOB0iQT1
wQocnEFYCJx5XFEnj4aLWpSHLEq/sSO+my+aPoTEsy20ajF+YLYZm0bZxH50CJYh
rkET4C2aC0XvhGp9k1JQ1o0W6+cFT5LTlXapsq8Btt31t+XDPX7RqGV4WGekt3hM
T7xRc7JWXdAQijIrbYi8mtbM07KEGnPU6IT8C47+0mSurpwLOoWL1tPgo6ePpLNi
c4quUMgh9RXVjeTyXOMmyYdeUm2gt7qErvQONli+6Epmhm0A2khpIMHSpQjTE8gV
rZp42a6+zg1iYy2vFBOmiQ17GRUl0A==
-----END CERTIFICATE-----
";

/// The update list of a title: https://a0.ww.np.dl.playstation.net/tpl/np/<ID>/<ID>-ver.xml (empty = no updates).
pub fn update_list_url(title_id: &str) -> String {
    format!("https://a0.ww.np.dl.playstation.net/tpl/np/{title_id}/{title_id}-ver.xml")
}

/// One update package of a title.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ps3UpdatePackage {
    /// The version the game has after it ("01.11").
    pub version: String,
    pub size: i64,
    /// SHA-1 of the package without its last 32 bytes (lowercase hex).
    pub sha1: String,
    pub url: String,
    /// The PS3 system software it needs ("04.4000"), when listed.
    pub system_version: Option<String>,
}

static SERIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z]{4}[0-9]{5}$").expect("static regex"));
static SHA1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("static regex"));
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,2}\.[0-9]{1,2}$").expect("static regex"));

static XML_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z_][A-Za-z0-9_-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("static regex")
});
static TITLEPATCH_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<titlepatch\b[^>]*>").expect("static regex"));
static PACKAGE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<package\b[^>]*>").expect("static regex"));
static SONY_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|\.)dl\.playstation\.net$").expect("static regex"));
static PKG_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.pkg$").expect("static regex"));
static DECIMAL_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("static regex")
});
// (?R): a line ends at \r as well as \n, as in JavaScript (a vfs.yml with Windows line endings).
static DEV_HDD0_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?mR)^/dev_hdd0/:[ \t]*(.*)$").expect("static regex"));

/// JS `String.prototype.trim` (WhiteSpace and LineTerminator: Rust's `trim` plus U+FEFF, minus U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

/// JavaScript's `Number(text)`: white space around it ignored, '' is 0, decimal, hex (0x), octal (0o) and binary
/// (0b) literals and "Infinity"; anything else is NaN.
fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefixes, radix) in [
        (["0x", "0X"], 16u32),
        (["0o", "0O"], 8u32),
        (["0b", "0B"], 2u32),
    ] {
        for prefix in prefixes {
            if let Some(digits) = t.strip_prefix(prefix) {
                if digits.is_empty() {
                    return f64::NAN;
                }
                let mut n = 0f64;
                for c in digits.chars() {
                    match c.to_digit(radix) {
                        Some(d) => n = n * f64::from(radix) + f64::from(d),
                        None => return f64::NAN,
                    }
                }
                return n;
            }
        }
    }
    if !DECIMAL_LITERAL.is_match(t) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn xml_attrs(tag: &str) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for m in XML_ATTR.captures_iter(tag) {
        let raw = m.get(2).or_else(|| m.get(3)).map_or("", |v| v.as_str());
        out.insert(
            m[1].to_string(),
            raw.replace("&amp;", "&")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">"),
        );
    }
    out
}

/// The packages of an update list (`<titlepatch titleid="..."><tag><package version size sha1sum url .../>`), oldest
/// first. Empty for an empty or unreadable list, another title's list, or packages that are not Sony's PKG downloads.
pub fn parse_update_list(xml: &str, title_id: &str) -> Vec<Ps3UpdatePackage> {
    let Some(head) = TITLEPATCH_TAG.find(xml) else {
        return Vec::new();
    };
    match xml_attrs(head.as_str()).get("titleid") {
        Some(listed) if listed.to_uppercase() == title_id.to_uppercase() => {}
        _ => return Vec::new(),
    }
    let mut out: Vec<Ps3UpdatePackage> = Vec::new();
    for m in PACKAGE_TAG.find_iter(xml) {
        let a = xml_attrs(m.as_str());
        let size = js_number(a.get("size").map_or("undefined", String::as_str));
        let sha1 = a.get("sha1sum").map_or("", String::as_str).to_lowercase();
        let url = a.get("url").map_or("", String::as_str);
        let version = a.get("version").map_or("", String::as_str);
        if !VERSION.is_match(version) || !size.is_finite() || size <= 32.0 {
            continue;
        }
        // PORT-NOTE: a size that is no whole number of bytes ("100.5", which the TS kept as it was) can be no
        // file's size: such a package could never pass the download's size check, so it is left out here.
        if size.fract() != 0.0 || size > 9_007_199_254_740_991.0 {
            continue;
        }
        if !SHA1.is_match(&sha1) || !is_sony_package_url(url) {
            continue;
        }
        out.push(Ps3UpdatePackage {
            version: version.to_string(),
            size: size as i64,
            sha1,
            url: url.to_string(),
            system_version: a.get("ps3_system_ver").cloned(),
        });
    }
    // Stable, as Array.prototype.sort.
    out.sort_by(|x, y| compare_versions(&x.version, &y.version).cmp(&0));
    out
}

/// A package URL from Sony's own download servers (http or https, *.dl.playstation.net, a .pkg).
pub fn is_sony_package_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    (u.scheme() == "http" || u.scheme() == "https")
        && SONY_HOST.is_match(u.host_str().unwrap_or(""))
        && PKG_PATH.is_match(u.path())
}

/// Compares "01.11" style versions numerically (-1, 0, 1).
pub fn compare_versions(a: &str, b: &str) -> i32 {
    // Number(n) || 0
    let parts = |v: &str| -> Vec<f64> {
        v.split('.')
            .map(|n| {
                let value = js_number(n);
                if value.is_nan() {
                    0.0
                } else {
                    value
                }
            })
            .collect()
    };
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let d = pa.get(i).copied().unwrap_or(0.0) - pb.get(i).copied().unwrap_or(0.0);
        // `if (d)`: a difference that is neither 0 nor NaN (Infinity - Infinity).
        match d.partial_cmp(&0.0) {
            Some(Ordering::Less) => return -1,
            Some(Ordering::Greater) => return 1,
            _ => {}
        }
    }
    0
}

/// The packages still to install, oldest first: every listed package newer than `installed` (a PS3 installs them one
/// after another too; most games list only their latest, which holds the earlier ones). `installed` None = unknown:
/// all of them.
pub fn pending_packages(
    packages: &[Ps3UpdatePackage],
    installed: Option<&str>,
) -> Vec<Ps3UpdatePackage> {
    let installed = installed.filter(|v| !v.is_empty());
    packages
        .iter()
        .filter(|p| installed.is_none_or(|v| compare_versions(&p.version, v) > 0))
        .cloned()
        .collect()
}

/// The version a PS3 game is at: the APP_VER of its installed update or PSN install (dev_hdd0\game\<ID>\PARAM.SFO),
/// else of the game folder itself (PS3_GAME\PARAM.SFO), else None (a disc image: its base version, not read).
pub async fn installed_version(
    dev0: impl AsRef<Path>,
    title_id: &str,
    game_folder: Option<&Path>,
) -> Option<String> {
    let mut candidates = vec![dev0.as_ref().join("game").join(title_id).join("PARAM.SFO")];
    if let Some(folder) = game_folder.filter(|f| !f.as_os_str().is_empty()) {
        candidates.push(folder.join("PS3_GAME").join("PARAM.SFO"));
        candidates.push(folder.join("PARAM.SFO"));
    }
    let mut best: Option<String> = None;
    for p in candidates {
        let Some(v) = sfo_file_string(&p, "APP_VER").await else {
            continue;
        };
        if !v.is_empty()
            && VERSION.is_match(&v)
            && best.as_deref().is_none_or(|b| compare_versions(&v, b) > 0)
        {
            best = Some(v);
        }
    }
    best
}

/// The dev_hdd0 an RPCS3 installs into: its config\vfs.yml's /dev_hdd0/ (PlayOut's own RPCS3 points it at
/// Emulation\Updates and DLC\PS3\dev_hdd0; one chosen in Settings may keep RPCS3's default, $(EmulatorDir)dev_hdd0/
/// next to it).
pub async fn rpcs3_dev0(exe: impl AsRef<Path>) -> PathBuf {
    let emu_dir = exe
        .as_ref()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let text = tokio::fs::read(emu_dir.join("config").join("vfs.yml"))
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let line = DEV_HDD0_LINE
        .captures(&text)
        .and_then(|m| m.get(1))
        .map(|m| {
            // .replace(/^["']|["']$/g, ''): one quote at each end.
            let trimmed = js_trim(m.as_str());
            let trimmed = trimmed.strip_prefix(['"', '\'']).unwrap_or(trimmed);
            trimmed.strip_suffix(['"', '\'']).unwrap_or(trimmed)
        })
        .unwrap_or("");
    // PORT-NOTE: the folder is put in as it is; in the TS a "$&" or "$$" in its name was a replacement pattern.
    let emu_dir_text = emu_dir.to_string_lossy();
    let value = (if line.is_empty() {
        "$(EmulatorDir)dev_hdd0/"
    } else {
        line
    })
    .replace("$(EmulatorDir)", &format!("{emu_dir_text}/"));
    crate::util::paths::resolve(emu_dir.join(value))
}

/// What a [`TextGet`] answers: the status and the body (text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextGetResponse {
    pub status: u16,
    pub body: String,
}

/// A GET that answers the status and the body (text), for the update list.
pub type TextGet = Arc<
    dyn Fn(String, Option<CancellationToken>) -> BoxFuture<'static, anyhow::Result<TextGetResponse>>
        + Send
        + Sync,
>;

/// The client of the update list request: it trusts SONY_UPDATE_CA only (see ps3_updates_tls.rs).
static SONY_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    let root = tls::pem_to_der(SONY_UPDATE_CA).ok_or("Sony's root certificate cannot be read")?;
    // The provider every other request of the app uses (reqwest's rustls-tls); rustls marks it deprecated only for
    // lacking post-quantum key exchange, which this server does not offer.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|err| err.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(tls::SingleRootVerifier::new(root, provider)))
        .with_no_client_auth();
    reqwest::Client::builder()
        // Node's https.request uses no proxy, whatever HTTPS_PROXY says.
        .no_proxy()
        .use_preconfigured_tls(config)
        // Node's https.request follows no redirect: one is an answer other than 200.
        .redirect(reqwest::redirect::Policy::none())
        // Node's `timeout`: 20 seconds without an answer or without more of it.
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| err.to_string())
});

/// What Node's fetch and https.request reject with when their signal aborts.
fn aborted() -> anyhow::Error {
    anyhow!("This operation was aborted")
}

async fn sony_get_text(url: String) -> anyhow::Result<TextGetResponse> {
    let client = SONY_CLIENT.as_ref().map_err(|err| anyhow!("{err}"))?;
    let no_answer = |err: reqwest::Error| -> anyhow::Error {
        if err.is_timeout() {
            anyhow!(t_main("mainEmulation.ps3.serverNoAnswer", None))
        } else {
            anyhow::Error::new(err)
        }
    };
    let mut res = client.get(&url).send().await.map_err(no_answer)?;
    let status = res.status().as_u16();
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(no_answer)? {
        if body.len() + chunk.len() > 1024 * 1024 {
            return Err(anyhow!(t_main("mainEmulation.ps3.listTooLarge", None)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(TextGetResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// The update list request: Sony's server, trusting SONY_UPDATE_CA only. Bodies over 1 MB are refused.
pub fn sony_get(
    url: String,
    signal: Option<CancellationToken>,
) -> BoxFuture<'static, anyhow::Result<TextGetResponse>> {
    async move {
        match signal {
            Some(signal) => {
                if signal.is_cancelled() {
                    return Err(aborted());
                }
                tokio::select! {
                    () = signal.cancelled() => Err(aborted()),
                    res = sony_get_text(url) => res,
                }
            }
            None => sony_get_text(url).await,
        }
    }
    .boxed()
}

/// The update packages Sony lists for `title_id` (empty when it has none). Fails when the server cannot be reached.
/// `get` defaults to [`sony_get`].
pub async fn fetch_update_list(
    title_id: &str,
    get: Option<TextGet>,
    signal: Option<CancellationToken>,
) -> anyhow::Result<Vec<Ps3UpdatePackage>> {
    if !SERIAL.is_match(title_id) {
        return Ok(Vec::new());
    }
    let url = update_list_url(title_id);
    let res = match get {
        Some(get) => get(url, signal).await?,
        None => sony_get(url, signal).await?,
    };
    // 404 (and an empty body) is how the server says a title has no updates.
    if res.status == 404 || js_trim(&res.body).is_empty() {
        return Ok(Vec::new());
    }
    if res.status != 200 {
        return Err(anyhow!(t_main(
            "mainEmulation.ps3.serverAnswered",
            Some(&translate_vars! { "status" => res.status, "titleId" => title_id }),
        )));
    }
    Ok(parse_update_list(&res.body, title_id))
}

/// What [`package_sha1`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSha1 {
    pub sha1: String,
    pub trailer_agrees: bool,
}

/// SHA-1 of a package without its last 32 bytes (where the PKG stores its own SHA-1), and whether that stored one
/// agrees.
pub async fn package_sha1(path: impl AsRef<Path>) -> anyhow::Result<PackageSha1> {
    let path = path.as_ref();
    let size = tokio::fs::metadata(path).await?.len();
    if size <= 32 {
        return Err(anyhow!(t_main("mainEmulation.ps3.notPkg", None)));
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut hash = Sha1::new();
    let mut left = size - 32;
    let mut buffer = vec![0u8; 1024 * 1024];
    while left > 0 {
        let want = usize::try_from(left).map_or(buffer.len(), |l| l.min(buffer.len()));
        let read = file.read(&mut buffer[..want]).await?;
        if read == 0 {
            // The file became shorter meanwhile: what is there is what is hashed (as a read stream would).
            break;
        }
        hash.update(&buffer[..read]);
        left -= read as u64;
    }
    let sha1 = hex::encode(hash.finalize());
    // The 20 bytes at size - 32; fewer when the file became shorter (the rest stay zero, as in a zeroed buffer).
    let mut tail = [0u8; 20];
    file.seek(io::SeekFrom::Start(size - 32)).await?;
    let mut filled = 0usize;
    while filled < tail.len() {
        let read = file.read(&mut tail[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(PackageSha1 {
        trailer_agrees: hex::encode(tail) == sha1,
        sha1,
    })
}

/// What a [`FileFetch`] answers: the part of a fetch `Response` the download reads.
pub struct FileFetchResponse {
    pub status: u16,
    /// The Content-Length header, when it is a number.
    pub content_length: Option<u64>,
    /// The body as it comes; None when the response has none.
    pub body: Option<BoxStream<'static, io::Result<Bytes>>>,
}

impl FileFetchResponse {
    /// `response.ok`: a status from 200 to 299.
    pub fn ok(&self) -> bool {
        (200..=299).contains(&self.status)
    }
}

/// Downloads a file (fetch: tests replace it), reporting the bytes as they come.
pub type FileFetch = Arc<
    dyn Fn(
            String,
            Option<CancellationToken>,
        ) -> BoxFuture<'static, anyhow::Result<FileFetchResponse>>
        + Send
        + Sync,
>;

static DOWNLOAD_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As Node's fetch: up to 20 redirects, 10 seconds to connect, and 5 minutes without an answer or without
        // more of the body (a stalled download fails instead of hanging).
        .redirect(reqwest::redirect::Policy::limited(20))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(300))
        .build()
        .unwrap_or_default()
});

/// The fetch a download uses when it is given none (the global `fetch` of the TS).
fn default_fetch(
    url: String,
    signal: Option<CancellationToken>,
) -> BoxFuture<'static, anyhow::Result<FileFetchResponse>> {
    async move {
        let send = DOWNLOAD_CLIENT.get(&url).send();
        let res = match &signal {
            Some(signal) => {
                if signal.is_cancelled() {
                    return Err(aborted());
                }
                tokio::select! {
                    () = signal.cancelled() => return Err(aborted()),
                    res = send => res?,
                }
            }
            None => send.await?,
        };
        let content_length = res
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let status = res.status().as_u16();
        Ok(FileFetchResponse {
            status,
            content_length,
            // A fetch Response of these statuses has no body (null).
            body: (!matches!(status, 204 | 205))
                .then(|| res.bytes_stream().map_err(io::Error::other).boxed()),
        })
    }
    .boxed()
}

/// Called with the bytes written so far and the package's size.
pub type OnBytes = Arc<dyn Fn(i64, i64) + Send + Sync>;

/// The options of [`download_package`].
#[derive(Clone, Default)]
pub struct DownloadPackageOptions {
    pub fetch: Option<FileFetch>,
    pub signal: Option<CancellationToken>,
    pub on_bytes: Option<OnBytes>,
}

/// Writes the body into `part`: never more than the listed size (a server sending more is cut off), stopping when
/// the signal aborts.
async fn write_body(
    mut body: BoxStream<'static, io::Result<Bytes>>,
    part: &Path,
    pkg: &Ps3UpdatePackage,
    options: &DownloadPackageOptions,
) -> anyhow::Result<()> {
    let mut file = tokio::fs::File::create(part).await?;
    let written = async {
        let mut bytes: i64 = 0;
        loop {
            let chunk = match &options.signal {
                Some(signal) => tokio::select! {
                    () = signal.cancelled() => return Err(aborted()),
                    chunk = body.next() => chunk,
                },
                None => body.next().await,
            };
            let Some(chunk) = chunk else {
                break;
            };
            let chunk = chunk?;
            bytes += chunk.len() as i64;
            if bytes > pkg.size {
                return Err(anyhow!(t_main(
                    "mainEmulation.ps3.tooLarge",
                    Some(&translate_vars! { "expected" => pkg.size }),
                )));
            }
            if let Some(on_bytes) = &options.on_bytes {
                on_bytes(bytes, pkg.size);
            }
            file.write_all(&chunk).await?;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    // What was written is on its way to the disk before the file is closed, whatever happened: the caller checks
    // the file's size, or deletes it.
    let flushed = file.flush().await;
    drop(file);
    written?;
    flushed?;
    Ok(())
}

/// Downloads `pkg` into `dir` (as <name>.part, renamed when complete and checked) and returns its path. The size and
/// the SHA-1 must match the update list's; a mismatch deletes the file and fails.
pub async fn download_package(
    pkg: &Ps3UpdatePackage,
    dir: impl AsRef<Path>,
    options: DownloadPackageOptions,
) -> anyhow::Result<PathBuf> {
    let dir = dir.as_ref();
    tokio::fs::create_dir_all(dir).await?;
    // Named by its checksum: safe on disk whatever the URL holds, and a finished one is found again.
    let dest = dir.join(format!("{}-{}.pkg", pkg.version, pkg.sha1));
    let part = {
        let mut name = dest.clone().into_os_string();
        name.push(".part");
        PathBuf::from(name)
    };
    let done = tokio::fs::metadata(&dest).await.ok();
    if done.is_some_and(|st| i64::try_from(st.len()).is_ok_and(|len| len == pkg.size))
        && package_sha1(&dest).await?.sha1 == pkg.sha1
    {
        return Ok(dest);
    }
    let res = match &options.fetch {
        Some(fetch) => fetch(pkg.url.clone(), options.signal.clone()).await?,
        None => default_fetch(pkg.url.clone(), options.signal.clone()).await?,
    };
    let ok = res.ok();
    let (status, listed) = (res.status, res.content_length);
    let Some(body) = res.body.filter(|_| ok) else {
        return Err(anyhow!(t_main(
            "mainEmulation.ps3.downloadFailed",
            Some(&translate_vars! { "status" => status }),
        )));
    };
    if let Some(listed) = listed.filter(|l| *l > 0) {
        if i64::try_from(listed).map_or(true, |l| l != pkg.size) {
            return Err(anyhow!(t_main(
                "mainEmulation.ps3.wrongSize",
                Some(&translate_vars! { "size" => listed, "expected" => pkg.size }),
            )));
        }
    }
    let finish = async {
        write_body(body, &part, pkg, &options).await?;
        let size = tokio::fs::metadata(&part).await?.len();
        if i64::try_from(size).map_or(true, |s| s != pkg.size) {
            return Err(anyhow!(t_main(
                "mainEmulation.ps3.incomplete",
                Some(&translate_vars! { "size" => size, "expected" => pkg.size }),
            )));
        }
        let PackageSha1 { sha1, .. } = package_sha1(&part).await?;
        if sha1 != pkg.sha1 {
            return Err(anyhow!(t_main("mainEmulation.ps3.checksum", None)));
        }
        remove_file_if_there(&dest).await?;
        tokio::fs::rename(&part, &dest).await?;
        Ok::<PathBuf, anyhow::Error>(dest.clone())
    };
    match finish.await {
        Ok(dest) => Ok(dest),
        Err(err) => {
            let _ = remove_file_if_there(&part).await;
            Err(err)
        }
    }
}

/// `fs.rm(path, { force: true })`: a file that is not there is no error.
async fn remove_file_if_there(path: &Path) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(err) if !crate::util::fs::is_missing(&err) => Err(err),
        _ => Ok(()),
    }
}
