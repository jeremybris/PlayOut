//! The update channels of Update all emulators (docs/emulator-setup.md, "Updates"): each resolves to the newest
//! nightly / dev build of one emulator, read from the feed the emulator's own updater uses where it has one (RPCS3,
//! Dolphin, mGBA, Ryujinx, PCSX2 and DuckStation's GitHub releases). The feeds were checked on 2026-11-18.
//!
//! A version is only compared for equality with the installed one (the manifest's), so it names the build exactly
//! (a commit, a build number, or a date plus a digest for a moving "latest" file).

use std::sync::LazyLock;

use anyhow::anyhow;
use indexmap::IndexMap;
use playout_shared::js_date::js_date_parse;
use regex::Regex;
use serde_json::Value;

use super::download::{fetch_headers, fetch_json, fetch_text, HttpDeps};
use super::sources::{
    digest_hex, dolphin_windows_url, js_source, last_segment, named, pick_asset, strings, Release,
    SHA256_WORD,
};
use super::types::{ResolvedDownload, SourceSpec};
use crate::util::google_drive::encode_uri_component;

/// The kinds [`resolve_update_source`] resolves: 'github-tag', 'github-newest', 'rpcs3', 'dolphin-dev',
/// 'ppsspp-dev', 'flycast-dev', 'melonds-nightly', 'mgba-dev', 'ryujinx-canary', 'scummvm-daily' and
/// 'retroarch-nightly'.
///
/// PORT-NOTE: TypeScript narrowed the union (`Extract<SourceSpec, ...>`); a Rust enum has no subset type, so this
/// is the whole enum and [`resolve_update_source`] fails for the other kinds.
pub type UpdateSourceSpec = SourceSpec;

const GITHUB_API: &str = "https://api.github.com/repos";
pub const RPCS3_UPDATE: &str =
    "https://update.rpcs3.net/?api=v3&c=0000000000000000000000000000000000000000&os_type=windows&os_arch=x64";
pub const DOLPHIN_DEV: &str = "https://dolphin-emu.org/update/latest/dev/";
pub const PPSSPP_STATUS: &str = "https://builds.ppsspp.org/meta/status.json";
pub const FLYCAST_BUCKET: &str = "https://flycast-builds.s3.fr-par.scw.cloud/";
pub const FLYCAST_LIST: &str =
    "https://flycast-builds.s3.fr-par.scw.cloud/?list-type=2&prefix=win/heads/master-";
pub const MELONDS_NIGHTLIES: &str = "https://melonds.kuribo64.net/nightlies.php";
pub const MGBA_LATEST: &str = "https://mgba.io/latest.ini";
pub const RYUJINX_CANARY: &str =
    "https://update.ryujinx.app/latest/query?os=windows&arch=x64&rc=canary";
pub const SCUMMVM_DAILY: &str =
    "https://buildbot.scummvm.org/dailybuilds/master/windows-x86-64-master-latest.zip";
pub const RETROARCH_NIGHTLY: &str = "https://buildbot.libretro.com/nightly/windows/x86_64/";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("update source pattern")
}

/// JS `\s` (what `trim()` removes).
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// JS `Number(text)`.
fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    for (prefixes, radix) in [
        (["0x", "0X"], 16u32),
        (["0o", "0O"], 8u32),
        (["0b", "0B"], 2u32),
    ] {
        if let Some(digits) = prefixes.iter().find_map(|p| t.strip_prefix(*p)) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |n, c| {
                n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if t.chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
    {
        t.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// JS `Number.parseInt(text, 10) || 0`.
fn parse_int_or_zero(text: &str) -> f64 {
    let t = text.trim_start_matches(is_js_space);
    let (sign, rest) = match t.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
    };
    let digits: &str = &rest[..rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len())];
    if digits.is_empty() {
        0.0
    } else {
        sign * digits.parse::<f64>().unwrap_or(0.0)
    }
}

/// JS `String(value)` of a JSON value, for a message.
fn js_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// `value.slice(0, n)` (UTF-16 units; the values cut here are ASCII ids and dates).
fn prefix(value: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in value.chars() {
        units += c.len_utf16();
        if units > n {
            break;
        }
        out.push(c);
    }
    out
}

/// A URL the feed gave: https only.
fn https_url(url: Option<&str>, what: &str) -> anyhow::Result<String> {
    if let Some(url) = url {
        if url::Url::parse(url).is_ok_and(|u| u.scheme() == "https") {
            return Ok(url.to_string());
        }
    }
    Err(anyhow!("{what} gave no usable https download link"))
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_.+-]{1,120}$"));

/// A version or file name taken from a feed, safe for logs, paths and the manifest.
fn token(value: Option<&str>, what: &str) -> anyhow::Result<String> {
    match value {
        Some(value) if TOKEN.is_match(value) => Ok(value.to_string()),
        _ => Err(anyhow!("{what} gave no usable version")),
    }
}

fn size_of_number(n: f64) -> Option<u64> {
    if n.is_finite() && n > 0.0 {
        // Math.round
        Some((n + 0.5).floor() as u64)
    } else {
        None
    }
}

fn size_of_text(value: Option<&str>) -> Option<u64> {
    size_of_number(js_number(value?))
}

fn size_of(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(s) => size_of_number(js_number(s)),
        Value::Number(n) => size_of_number(n.as_f64()?),
        _ => None,
    }
}

static HEX64: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[0-9a-f]{64}$"));

fn hex64(value: Option<&str>) -> Option<String> {
    let value = js_trim(value?);
    HEX64.is_match(value).then(|| value.to_lowercase())
}

/// The string at a JSON pointer, when there is one.
fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn download(version: String, url: String, file_name: String) -> ResolvedDownload {
    ResolvedDownload {
        version,
        url,
        file_name,
        sha256: None,
        size: None,
    }
}

/// DuckStation: the release under its fixed "preview" tag; the version is its publish date plus the file's digest.
async fn github_tag(
    repo: &str,
    tag: &str,
    asset: &Regex,
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    named(&format!("GitHub {repo} {tag} build"), || async {
        let release: Release = fetch_json(
            &format!(
                "{GITHUB_API}/{repo}/releases/tags/{}",
                encode_uri_component(tag)
            ),
            deps,
            None,
        )
        .await?;
        let d = pick_asset(&release, asset, repo)?;
        let found = release
            .assets
            .as_ref()
            .and_then(|assets| assets.iter().find(|a| asset.is_match(&a.name)));
        let date = found
            .and_then(|a| a.extra.get("updated_at"))
            .and_then(Value::as_str)
            .or_else(|| release.extra.get("published_at").and_then(Value::as_str))
            .unwrap_or("");
        let date = prefix(date, 10);
        let id = match digest_hex(found.and_then(|a| a.digest.as_deref())) {
            Some(digest) => prefix(&digest, 8),
            None => match found.and_then(|a| a.extra.get("id")) {
                None | Some(Value::Null) => "unknown".to_string(),
                Some(id) => js_text(id),
            },
        };
        let date = if date.is_empty() {
            "unknown".to_string()
        } else {
            date
        };
        Ok(vec![ResolvedDownload {
            version: format!("{tag}-{date}-{id}"),
            ..d
        }])
    })
    .await
}

static DIGITS: LazyLock<Regex> = LazyLock::new(|| re(r"[0-9]+"));

/// Orders release tags by version: numbers first (v2.9.183 > v2.8.3, 2127.0-rc4 > 2126.2), then a release above its
/// own pre-releases (2127.0 > 2127.0-rc4), then the pre-release number (rc4 > rc3). Positive when `a` is newer.
pub fn compare_tags(a: &str, b: &str) -> f64 {
    struct Parts {
        base: Vec<f64>,
        pre: Option<Vec<f64>>,
    }
    fn split(tag: &str) -> Parts {
        let t = js_trim(tag).trim_start_matches(|c: char| !c.is_ascii_digit());
        let i = t.find(['-', '+']);
        let base = match i {
            Some(i) => &t[..i],
            None => t,
        }
        .split('.')
        .map(parse_int_or_zero)
        .collect();
        let rest = match i {
            Some(i) => &t[i + 1..],
            None => "",
        };
        let pre = if rest.is_empty() {
            None
        } else {
            let numbers: Vec<f64> = DIGITS
                .find_iter(rest)
                .map(|m| js_number(m.as_str()))
                .collect();
            Some(if numbers.is_empty() {
                vec![0.0]
            } else {
                numbers
            })
        };
        Parts { base, pre }
    }
    fn nums(x: &[f64], y: &[f64]) -> f64 {
        for k in 0..x.len().max(y.len()) {
            let d = x.get(k).copied().unwrap_or(0.0) - y.get(k).copied().unwrap_or(0.0);
            // JS `if (d)`: NaN (two numbers too long for a double) is no difference.
            if d != 0.0 && !d.is_nan() {
                return d;
            }
        }
        0.0
    }
    let pa = split(a);
    let pb = split(b);
    let base = nums(&pa.base, &pb.base);
    if base != 0.0 {
        return base;
    }
    match (&pa.pre, &pb.pre) {
        (Some(x), Some(y)) => nums(x, y),
        (Some(_), None) => -1.0,
        (None, Some(_)) => 1.0,
        (None, None) => 0.0,
    }
}

/// The newest release, pre-releases included (drafts never), by version (the list is in creation order: a hotfix of
/// an older line comes after newer nightlies), among those that already have a matching file (a nightly is
/// published before its files are uploaded). The asset is the first pattern's match, else the next one's.
async fn github_newest(
    repo: &str,
    assets: &[Regex],
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    named(&format!("GitHub {repo} newest build"), || async {
        let releases: Value = fetch_json(
            &format!("{GITHUB_API}/{repo}/releases?per_page=20"),
            deps,
            None,
        )
        .await?;
        let Value::Array(releases) = releases else {
            return Err(anyhow!("the release list is not a list"));
        };
        let mut best: Option<(Release, &Regex)> = None;
        for entry in releases {
            // Truthy `draft` (the API gives a boolean).
            let draft = match entry.get("draft") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => false,
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
                Some(_) => true,
            };
            let Ok(release) = serde_json::from_value::<Release>(entry) else {
                continue;
            };
            let Some(tag) = release.tag_name.as_deref().filter(|t| !t.is_empty()) else {
                continue;
            };
            if draft {
                continue;
            }
            let asset = assets.iter().find(|p| {
                release
                    .assets
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|a| p.is_match(&a.name)))
            });
            let Some(asset) = asset else {
                continue;
            };
            let newer = match &best {
                None => true,
                Some((current, _)) => {
                    compare_tags(tag, current.tag_name.as_deref().unwrap_or("")) > 0.0
                }
            };
            if newer {
                best = Some((release, asset));
            }
        }
        let Some((release, asset)) = best else {
            return Err(anyhow!(
                "no recent release has a file matching {}",
                assets.first().map(js_source).unwrap_or_default()
            ));
        };
        Ok(vec![pick_asset(&release, asset, repo)?])
    })
    .await
}

/// RPCS3: update.rpcs3.net (what Help > Check for updates reads), with its SHA-256 and size.
async fn rpcs3(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("RPCS3 update server", || async {
        let feed: Value = fetch_json(RPCS3_UPDATE, deps, None).await?;
        // -1: our commit is unknown (we send none), 0: current, 1: newer; anything else is a server error.
        if let Some(code) = feed.get("return_code") {
            let known = code
                .as_f64()
                .is_some_and(|c| c == -1.0 || c == 0.0 || c == 1.0);
            if !known {
                return Err(anyhow!("the server answered code {}", js_text(code)));
            }
        }
        let version = token(text_at(&feed, "/latest_build/version"), "the server")?;
        let url = https_url(
            text_at(&feed, "/latest_build/windows/download"),
            "the server",
        )?;
        let file_name = match last_segment(&url) {
            "" => format!("rpcs3-{version}.7z"),
            name => name.to_string(),
        };
        Ok(vec![ResolvedDownload {
            sha256: hex64(text_at(&feed, "/latest_build/windows/checksum")),
            size: size_of(feed.pointer("/latest_build/windows/size")),
            ..download(version, url, file_name)
        }])
    })
    .await
}

static X64_7Z: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)-x64\.7z$"));

/// Dolphin: the dev track of its update service (its own updater's), the Windows x64 7z.
async fn dolphin_dev(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("Dolphin update service (dev)", || async {
        let info: Value = fetch_json(DOLPHIN_DEV, deps, None).await?;
        let url = https_url(dolphin_windows_url(&info), "the dev track")?;
        if !X64_7Z.is_match(&url) {
            return Err(anyhow!("the dev track lists no Windows x64 7z"));
        }
        let version = token(text_at(&info, "/shortrev"), "the dev track")?;
        let file_name = match last_segment(&url) {
            "" => "dolphin-x64.7z".to_string(),
            name => name.to_string(),
        };
        Ok(vec![download(version, url, file_name)])
    })
    .await
}

static PPSSPP_ZIP: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^ppsspp_win_[A-Za-z0-9_.+-]+\.zip$"));

/// PPSSPP: the buildbot's newest finished build (status.json "latest"; "building" may be older and has no files).
async fn ppsspp_dev(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("PPSSPP buildbot", || async {
        let status: Value = fetch_json(PPSSPP_STATUS, deps, None).await?;
        let version = token(text_at(&status, "/latest/description"), "the buildbot")?;
        let file = status
            .pointer("/latest/builds/Windows")
            .map(strings)
            .unwrap_or_default()
            .into_iter()
            .map(last_segment)
            .find(|s| PPSSPP_ZIP.is_match(s));
        let Some(file) = file else {
            return Err(anyhow!("build {version} has no Windows zip"));
        };
        let url = format!(
            "https://builds.ppsspp.org/builds/{}/{file}",
            encode_uri_component(&version)
        );
        Ok(vec![download(version, url, file.to_string())])
    })
    .await
}

static FLYCAST_CONTENTS: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<Contents>(.*?)</Contents>"));
static FLYCAST_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"<Key>([^<]+)</Key>"));
static FLYCAST_MASTER: LazyLock<Regex> =
    LazyLock::new(|| re(r"^win/heads/master-([0-9a-f]{40})/flycast\.zip$"));
static FLYCAST_MODIFIED: LazyLock<Regex> =
    LazyLock::new(|| re(r"<LastModified>([^<]+)</LastModified>"));
static FLYCAST_SIZE: LazyLock<Regex> = LazyLock::new(|| re(r"<Size>([0-9]+)</Size>"));

/// Flycast: the newest master build in its CI bucket (an S3 listing; keys are not in date order).
async fn flycast_dev(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    struct Best {
        key: String,
        sha: String,
        at: String,
        size: Option<u64>,
    }
    named("Flycast build bucket", || async {
        let xml = fetch_text(FLYCAST_LIST, deps).await?;
        let mut best: Option<Best> = None;
        for m in FLYCAST_CONTENTS.captures_iter(&xml) {
            let body = &m[1];
            let Some(key) = FLYCAST_KEY.captures(body).map(|c| c[1].to_string()) else {
                continue;
            };
            let Some(sha) = FLYCAST_MASTER.captures(&key).map(|c| c[1].to_string()) else {
                continue;
            };
            let at = FLYCAST_MODIFIED
                .captures(body)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            if best.as_ref().map_or(true, |b| at > b.at) {
                let size = size_of_text(
                    FLYCAST_SIZE
                        .captures(body)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str()),
                );
                best = Some(Best { key, sha, at, size });
            }
        }
        let Some(best) = best else {
            return Err(anyhow!("no Windows master build is listed"));
        };
        let short = prefix(&best.sha, 7);
        Ok(vec![ResolvedDownload {
            size: best.size,
            ..download(
                format!("master-{short}"),
                format!("{FLYCAST_BUCKET}{}", best.key),
                format!("flycast-master-{short}.zip"),
            )
        }])
    })
    .await
}

static MELONDS_ENTRY: LazyLock<Regex> =
    LazyLock::new(|| re(r#"href="(nightly/([0-9]+)/melonDS-windows-x86_64\.zip)""#));
static MELONDS_COMMIT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Commit\s+([0-9a-f]{7,40})"));

/// melonDS: the newest entry of its nightlies page (one per master commit, newest first), with its SHA-256.
async fn melonds_nightly(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("melonDS nightlies", || async {
        let html = fetch_text(MELONDS_NIGHTLIES, deps).await?;
        let Some(m) = MELONDS_ENTRY.captures(&html) else {
            return Err(anyhow!("no Windows x86_64 nightly is listed"));
        };
        let index = m.get(0).map(|whole| whole.start()).unwrap_or(0);
        // The checksum is in the same table row; the commit in the entry's title above it.
        let after = &html[index..];
        let row: String = match after.find("</tr>") {
            Some(end) => after[..end + 1].to_string(),
            None => prefix(after, 600),
        };
        let sha256 = SHA256_WORD.captures(&row).map(|c| c[1].to_lowercase());
        let before = &html[..index];
        let commit = MELONDS_COMMIT
            .captures_iter(before)
            .last()
            .map(|c| prefix(&c[1], 7));
        let id = commit.unwrap_or_else(|| m[2].to_string());
        Ok(vec![ResolvedDownload {
            sha256,
            ..download(
                format!("nightly-{id}"),
                format!("https://melonds.kuribo64.net/{}", &m[1]),
                format!("melonDS-nightly-{id}-windows-x86_64.zip"),
            )
        }])
    })
    .await
}

static INI_HEAD: LazyLock<Regex> = LazyLock::new(|| re(r"^\[([^\]]+)\]$"));
/// `/^([\w.-]+)\s*[:=]\s*(.*)$/` (the JS `.` stops at every line terminator).
static INI_KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([A-Za-z0-9_.-]+)\s*[:=]\s*([^\n\r\u{2028}\u{2029}]*)$"));

/// `key: value` lines of one [section] of mGBA's latest.ini.
pub fn ini_section(text: &str, section: &str) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    let mut inside = false;
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let line = js_trim(raw);
        if let Some(head) = INI_HEAD.captures(line) {
            inside = &head[1] == section;
            continue;
        }
        if !inside {
            continue;
        }
        if let Some(kv) = INI_KEY_VALUE.captures(line) {
            out.insert(kv[1].to_string(), js_trim(&kv[2]).to_string());
        }
    }
    out
}

static MGBA_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_./-]+\.7z$"));

/// mGBA: the dev build of its update manifest (what its own updater reads), with its SHA-256 and size.
async fn mgba_dev(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("mGBA update manifest", || async {
        let text = fetch_text(MGBA_LATEST, deps).await?;
        let meta = ini_section(&text, "meta");
        let bucket = https_url(meta.get("bucket").map(String::as_str), "the manifest")?;
        let win = ini_section(&text, "platform.win64");
        let name = match win.get("dev.name") {
            Some(name) if MGBA_NAME.is_match(name) && !name.contains("..") => name.as_str(),
            _ => return Err(anyhow!("the manifest lists no Windows x64 dev build")),
        };
        let rev = win.get("dev.rev").filter(|rev| !rev.is_empty());
        let commit = win
            .get("dev.commit")
            .map(|commit| prefix(commit, 7))
            .filter(|commit| !commit.is_empty());
        let file_name = last_segment(name);
        let wanted = match rev {
            Some(rev) => match &commit {
                Some(commit) => format!("r{rev}-{commit}"),
                None => format!("r{rev}"),
            },
            None => file_name
                .strip_suffix(".7z")
                .unwrap_or(file_name)
                .to_string(),
        };
        let version = token(Some(wanted.as_str()), "the manifest")?;
        let base = if bucket.ends_with('/') {
            bucket
        } else {
            format!("{bucket}/")
        };
        let url = url::Url::parse(&base)?.join(name)?.to_string();
        Ok(vec![ResolvedDownload {
            sha256: hex64(win.get("dev.sha256").map(String::as_str)),
            size: size_of_text(win.get("dev.size").map(String::as_str)),
            ..download(version, url, file_name.to_string())
        }])
    })
    .await
}

static WIN_X64_ZIP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)win_x64\.zip$"));

/// Ryujinx: the canary channel of its update server (what its own updater asks).
async fn ryujinx_canary(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("Ryujinx update server (canary)", || async {
        let info: Value = fetch_json(RYUJINX_CANARY, deps, None).await?;
        let version = token(text_at(&info, "/tag"), "the server")?;
        let url = https_url(text_at(&info, "/download_url"), "the server")?;
        let file_name = last_segment(&url).to_string();
        if !WIN_X64_ZIP.is_match(&file_name) {
            return Err(anyhow!("the server gave no Windows x64 zip"));
        }
        Ok(vec![download(version, url, file_name)])
    })
    .await
}

/// ScummVM: the daily build of master (a fixed -latest URL; the version is its date and ETag).
async fn scummvm_daily(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("ScummVM daily builds", || async {
        let headers = fetch_headers(SCUMMVM_DAILY, deps).await?;
        let modified = js_date_parse(&headers.get("last-modified").unwrap_or_default());
        let etag = headers.get("etag").unwrap_or_default();
        let etag: String = etag
            .strip_prefix("W/")
            .unwrap_or(&etag)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(8)
            .collect();
        if modified.is_none() && etag.is_empty() {
            return Err(anyhow!("the build has no date or tag"));
        }
        let date = match modified {
            Some(modified) => modified.format("%Y-%m-%d").to_string(),
            None => "unknown".to_string(),
        };
        let version = if etag.is_empty() {
            format!("master-{date}")
        } else {
            format!("master-{date}-{etag}")
        };
        Ok(vec![ResolvedDownload {
            size: size_of_text(headers.get("content-length").as_deref()),
            ..download(
                version,
                SCUMMVM_DAILY.to_string(),
                "scummvm-windows-x86-64-master-latest.zip".to_string(),
            )
        }])
    })
    .await
}

static RETROARCH_SNAPSHOT: LazyLock<Regex> =
    LazyLock::new(|| re(r"([0-9]{4}-[0-9]{2}-[0-9]{2})_RetroArch\.7z"));

/// RetroArch: the nightly frontend (RetroArch_update.7z: the program, no assets or settings) and its cores.
async fn retroarch_nightly(deps: &HttpDeps) -> anyhow::Result<Vec<ResolvedDownload>> {
    named("libretro buildbot (RetroArch nightly)", || async {
        let html = fetch_text(RETROARCH_NIGHTLY, deps).await?;
        let date = RETROARCH_SNAPSHOT
            .captures_iter(&html)
            .map(|m| m[1].to_string())
            .max();
        let date = match date {
            Some(date)
                if html.contains("RetroArch_update.7z") && html.contains("RetroArch_cores.7z") =>
            {
                date
            }
            _ => return Err(anyhow!("the nightly folder lists no RetroArch build")),
        };
        let version = format!("nightly-{date}");
        Ok(vec![
            download(
                version.clone(),
                format!("{RETROARCH_NIGHTLY}RetroArch_update.7z"),
                "RetroArch_update.7z".to_string(),
            ),
            download(
                version,
                format!("{RETROARCH_NIGHTLY}RetroArch_cores.7z"),
                "RetroArch_cores.7z".to_string(),
            ),
        ])
    })
    .await
}

/// The files of the newest build on an update channel.
pub async fn resolve_update_source(
    spec: &UpdateSourceSpec,
    deps: &HttpDeps,
) -> anyhow::Result<Vec<ResolvedDownload>> {
    match spec {
        SourceSpec::GithubTag { repo, tag, asset } => github_tag(repo, tag, asset, deps).await,
        SourceSpec::GithubNewest { repo, asset } => github_newest(repo, asset, deps).await,
        SourceSpec::Rpcs3 => rpcs3(deps).await,
        SourceSpec::DolphinDev => dolphin_dev(deps).await,
        SourceSpec::PpssppDev => ppsspp_dev(deps).await,
        SourceSpec::FlycastDev => flycast_dev(deps).await,
        SourceSpec::MelondsNightly => melonds_nightly(deps).await,
        SourceSpec::MgbaDev => mgba_dev(deps).await,
        SourceSpec::RyujinxCanary => ryujinx_canary(deps).await,
        SourceSpec::ScummvmDaily => scummvm_daily(deps).await,
        SourceSpec::RetroarchNightly => retroarch_nightly(deps).await,
        // Unreachable through the TypeScript types (see UpdateSourceSpec).
        other => Err(anyhow!("{} is not an update channel", other.kind())),
    }
}
