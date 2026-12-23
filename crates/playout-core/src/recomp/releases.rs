// A recompilation's releases (GitHub, GitLab or Codeberg/Forgejo), all mapped to GitHub's shape, through the
// conditional-GET cache (a revalidation answered 304 does not count against GitHub's 60-an-hour anonymous limit);
// which release to offer, whether a tag is newer than the installed one, and the project's README.

use std::sync::LazyLock;

use anyhow::anyhow;
use indexmap::IndexMap;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::recomp::{RecompHost, RecompRelease, RecompReleaseAsset};

use super::assets::{is_side_piece, pick_windows_asset, AssetHint, ReleaseAsset};
use super::http_cache::{cached_fetch, CachedFetchDeps, CachedFetchOptions};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GhRelease {
    pub tag_name: String,
    pub name: Option<String>,
    pub published_at: Option<String>,
    pub prerelease: bool,
    pub draft: bool,
    pub body: Option<String>,
    pub html_url: String,
    pub assets: Vec<ReleaseAsset>,
}

/// Release lists are fresh for 6 hours (RecompLauncher's RELEASES_FRESH); a forced check revalidates.
const RELEASES_MAX_AGE_MS: i64 = 6 * 3_600_000;
const README_MAX_AGE_MS: i64 = 24 * 3_600_000;
/// A README larger than this is cut (some embed whole changelogs).
const README_MAX_CHARS: usize = 200 * 1024;

// The `i` patterns ignore case for ASCII only (`(?i-u:...)`), as a JS `/i` without `u` does: Unicode folding would also
// take "ſ" (U+017F) for an "s" and the Kelvin sign for a "k".
fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

/// `typeof v === 'string' ? v : null`.
fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// A finite number that is not negative, else 0.
fn num(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(u) => u,
            None => match n.as_f64() {
                // PORT-NOTE: sizes are whole bytes; a fractional one (never sent by a host) loses its fraction.
                Some(f) if f.is_finite() && f >= 0.0 => f as u64,
                _ => 0,
            },
        },
        _ => 0,
    }
}

/// JS `String.prototype.trim`: white space, line ends and the byte order mark (not U+0085, which Rust counts too).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

/// The characters `encodeURIComponent` leaves as they are, besides letters and digits: `- _ . ! ~ * ' ( )`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// JS `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

/// JS `decodeURIComponent`: fails ("URI malformed") on a `%` that is not followed by two hex digits and on bytes
/// that are not UTF-8.
fn decode_uri_component(text: &str) -> anyhow::Result<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(byte) => {
                    out.push(byte);
                    i += 3;
                }
                None => return Err(anyhow!("URI malformed")),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| anyhow!("URI malformed"))
}

/// JS `Date.parse`, in milliseconds since the epoch; None is JS's NaN.
pub(crate) use playout_shared::js_date::date_parse_ms as date_parse;

fn host_name(host: RecompHost) -> &'static str {
    match host {
        RecompHost::Gitlab => "GitLab",
        RecompHost::Codeberg => "Codeberg",
        RecompHost::Github => "GitHub",
    }
}

/// The project's repository is gone: the host answered 404 for its release list (cached as an empty body). A
/// repository without releases answers an empty list ("[]"), never 404, so this always means removed, renamed or
/// made private.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RepoNotFound {
    pub host: RecompHost,
    pub repo: String,
    pub message: String,
}

impl RepoNotFound {
    pub fn new(host: RecompHost, repo: &str) -> Self {
        RepoNotFound {
            host,
            repo: repo.to_string(),
            message: format!(
                "{repo} was not found on {} (removed, renamed or made private)",
                host_name(host)
            ),
        }
    }
}

fn parse_list(body: &str, what: &str) -> anyhow::Result<Vec<Value>> {
    let data: Value =
        serde_json::from_str(body).map_err(|_| anyhow!("{what} did not answer with JSON"))?;
    match data {
        Value::Array(list) => Ok(list),
        _ => Err(anyhow!("{what} did not answer with a release list")),
    }
}

/// GitHub's and Forgejo's release objects (Forgejo uses GitHub's field names).
fn from_github_shape(r: &Value) -> Option<GhRelease> {
    let r = r.as_object()?;
    let tag = str_of(r.get("tag_name")).filter(|t| !t.is_empty())?;
    let mut assets: Vec<ReleaseAsset> = Vec::new();
    if let Some(Value::Array(list)) = r.get("assets") {
        for a in list {
            let Some(a) = a.as_object() else { continue };
            let name = str_of(a.get("name")).filter(|n| !n.is_empty());
            let url = str_of(a.get("browser_download_url")).filter(|u| !u.is_empty());
            let (Some(name), Some(url)) = (name, url) else {
                continue;
            };
            assets.push(ReleaseAsset {
                name,
                size: num(a.get("size")),
                browser_download_url: url,
                digest: str_of(a.get("digest")),
            });
        }
    }
    Some(GhRelease {
        tag_name: tag,
        name: str_of(r.get("name")),
        published_at: str_of(r.get("published_at")).or_else(|| str_of(r.get("created_at"))),
        prerelease: r.get("prerelease") == Some(&Value::Bool(true)),
        draft: r.get("draft") == Some(&Value::Bool(true)),
        body: str_of(r.get("body")),
        html_url: str_of(r.get("html_url")).unwrap_or_default(),
        assets,
    })
}

/// GitLab's release objects: links instead of uploaded assets, no sizes or digests, upcoming = not out yet.
/// Fails as `decodeURIComponent` does, on a link whose name must be read from a malformed URL.
fn from_gitlab(r: &Value, repo: &str) -> anyhow::Result<Option<GhRelease>> {
    let Some(r) = r.as_object() else {
        return Ok(None);
    };
    let Some(tag) = str_of(r.get("tag_name")).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let links: &[Value] = r
        .get("assets")
        .and_then(Value::as_object)
        .and_then(|a| a.get("links"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut assets: Vec<ReleaseAsset> = Vec::new();
    for l in links {
        let Some(l) = l.as_object() else { continue };
        let url = str_of(l.get("direct_asset_url")).or_else(|| str_of(l.get("url")));
        let name = match str_of(l.get("name")) {
            Some(name) => Some(name),
            None => match url.as_deref().filter(|u| !u.is_empty()) {
                Some(u) => Some(decode_uri_component(u.rsplit('/').next().unwrap_or(""))?),
                None => None,
            },
        };
        let (Some(name), Some(url)) = (
            name.filter(|n| !n.is_empty()),
            url.filter(|u| !u.is_empty()),
        ) else {
            continue;
        };
        assets.push(ReleaseAsset {
            name,
            size: 0,
            browser_download_url: url,
            digest: None,
        });
    }
    let self_link = r
        .get("_links")
        .and_then(Value::as_object)
        .and_then(|links| str_of(links.get("self")));
    Ok(Some(GhRelease {
        name: str_of(r.get("name")),
        published_at: str_of(r.get("released_at")).or_else(|| str_of(r.get("created_at"))),
        prerelease: false,
        draft: r.get("upcoming_release") == Some(&Value::Bool(true)),
        body: str_of(r.get("description")),
        html_url: self_link.unwrap_or_else(|| {
            format!(
                "https://gitlab.com/{repo}/-/releases/{}",
                encode_uri_component(&tag)
            )
        }),
        tag_name: tag,
        assets,
    }))
}

/// The release-list URL of a project (GitLab's project path is URL-encoded as one segment).
pub fn releases_url(host: RecompHost, repo: &str) -> String {
    match host {
        RecompHost::Gitlab => format!(
            "https://gitlab.com/api/v4/projects/{}/releases?per_page=30",
            encode_uri_component(repo)
        ),
        RecompHost::Codeberg => {
            format!("https://codeberg.org/api/v1/repos/{repo}/releases?limit=30")
        }
        RecompHost::Github => format!("https://api.github.com/repos/{repo}/releases?per_page=30"),
    }
}

/// The options of [`fetch_releases`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchReleasesOptions {
    pub force: Option<bool>,
}

/// The project's releases, newest first as the host lists them. Fails when the host fails and nothing is cached, and
/// with RepoNotFound when the repository no longer exists.
///
/// PORT-NOTE: the TS `entry: Pick<RecompEntry, 'host' | 'repo'>` is the two arguments `host` and `repo` (here, in
/// [`releases_url`], [`RepoNotFound::new`] and [`fetch_readme`]).
pub async fn fetch_releases(
    host: RecompHost,
    repo: &str,
    deps: &CachedFetchDeps,
    opts: FetchReleasesOptions,
) -> anyhow::Result<Vec<GhRelease>> {
    let url = releases_url(host, repo);
    let mut headers: IndexMap<String, String> = IndexMap::new();
    headers.insert(
        "Accept".to_string(),
        if host == RecompHost::Github {
            "application/vnd.github+json"
        } else {
            "application/json"
        }
        .to_string(),
    );
    let result = cached_fetch(
        &url,
        deps,
        CachedFetchOptions {
            max_age_ms: RELEASES_MAX_AGE_MS,
            force: opts.force,
            headers: Some(headers),
            ..Default::default()
        },
    )
    .await?;
    let body = result.body;
    // A 404 is cached as an empty body (so a missing repo is not asked again on every check).
    if js_trim(&body).is_empty() {
        return Err(RepoNotFound::new(host, repo).into());
    }
    let what = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let list = parse_list(&body, &what)?;
    let mut out: Vec<GhRelease> = Vec::with_capacity(list.len());
    for r in &list {
        let mapped = if host == RecompHost::Gitlab {
            from_gitlab(r, repo)?
        } else {
            from_github_shape(r)
        };
        if let Some(release) = mapped {
            out.push(release);
        }
    }
    Ok(out)
}

static SHA256_DIGEST: LazyLock<Regex> = LazyLock::new(|| re(r"^(?i-u:sha256:([0-9a-f]{64}))$"));

/// "sha256:<64 hex>" -> the lowercase hex, else None.
pub fn sha256_from_digest(d: Option<&str>) -> Option<String> {
    let m = SHA256_DIGEST.captures(js_trim(d.unwrap_or("")))?;
    Some(m.get(1)?.as_str().to_lowercase())
}

/// Tags compare without a leading "v" and ignoring case.
pub fn same_tag(a: &str, b: &str) -> bool {
    fn clean(t: &str) -> String {
        let t = js_trim(t).to_lowercase();
        // /^v(?=\d)/
        let mut chars = t.chars();
        if chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit()) {
            t[1..].to_string()
        } else {
            t
        }
    }
    clean(a) == clean(b)
}

static NOT_A_RELEASE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i-u:not)[\s_-]*(?i-u:a)[\s_-]*(?i-u:release)|(?i-u:test)[\s_-]*(?i-u:file|build)?[\s_-]*(?i-u:only)",
    )
});

/// Releases that say they are not real releases (test uploads), never offered.
fn not_a_release(r: &GhRelease) -> bool {
    let text = format!("{} {}", r.name.as_deref().unwrap_or(""), r.tag_name);
    NOT_A_RELEASE.is_match(&text)
}

static VERSION_NUMBERS: LazyLock<Regex> =
    LazyLock::new(|| re(r"([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?(?:\.([0-9]+))?"));
static PRE_RELEASE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(alpha|beta|rc|pre|preview|dev|nightly|test)[^0-9]*([0-9]+)?"));

/// A comparable version key from a tag: up to four numbers, then 1 for a final release or 0 for a pre-release
/// (alpha/beta/rc/pre/dev/nightly) and its number. None when the tag has no number.
pub fn version_key(tag: &str) -> Option<Vec<f64>> {
    let t = tag.to_lowercase();
    let m = VERSION_NUMBERS.captures(&t)?;
    // `Number(digits)`: a run of digits always reads as a number (a very long one loses precision, as in JS).
    let number = |g: Option<regex::Match<'_>>| -> f64 {
        g.and_then(|g| g.as_str().parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let mut key: Vec<f64> = (1..=4).map(|i| number(m.get(i))).collect();
    let rest = &t[m.get(0)?.end()..];
    match PRE_RELEASE.captures(rest) {
        Some(pre) => {
            key.push(0.0);
            key.push(number(pre.get(2)));
        }
        None => {
            key.push(1.0);
            key.push(0.0);
        }
    }
    Some(key)
}

fn compare_keys(a: &[f64], b: &[f64]) -> f64 {
    for i in 0..a.len().max(b.len()) {
        let d = a.get(i).copied().unwrap_or(0.0) - b.get(i).copied().unwrap_or(0.0);
        if d != 0.0 {
            return d;
        }
    }
    0.0
}

fn time_of(r: &GhRelease) -> Option<i64> {
    r.published_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .and_then(date_parse)
}

static NOT_LETTERS: LazyLock<Regex> = LazyLock::new(|| re(r"[^a-z]+"));

/// The letters in front of a tag's version number ("v1.2" -> "", "geometrywars3-v1" -> "geometrywars").
fn tag_prefix(tag: &str) -> String {
    let t = js_trim(tag).to_lowercase();
    let front = match t.find(|c: char| c.is_ascii_digit()) {
        Some(at) => &t[..at],
        None => t.as_str(),
    };
    let letters = NOT_LETTERS.replace_all(front, "").into_owned();
    if letters == "v" {
        String::new()
    } else {
        letters
    }
}

/// Version order of two tags numbered the same way (the same letters in front of the number), else None: a backport
/// ("v1.9.5" published after "v2.0.0") is still older, while "geometrywars3-v1" and "splitsecond-v2" say nothing.
fn compare_versions(a: &str, b: &str) -> Option<f64> {
    if tag_prefix(a) != tag_prefix(b) {
        return None;
    }
    let ka = version_key(a)?;
    let kb = version_key(b)?;
    Some(compare_keys(&ka, &kb))
}

/// `releases.indexOf(r)`: the place of this very release in the list, -1 when it is not one of its items.
fn index_of(releases: &[GhRelease], r: &GhRelease) -> f64 {
    releases
        .iter()
        .position(|x| std::ptr::eq(x, r))
        .map_or(-1.0, |i| i as f64)
}

/// Positive when release `a` is newer than `b`: by version when both tags are numbered the same way, else (or on a
/// tie) by publish date (both known), else by list order (hosts list newest first).
fn compare_releases(a: &GhRelease, b: &GhRelease, releases: &[GhRelease]) -> f64 {
    if let Some(by_version) = compare_versions(&a.tag_name, &b.tag_name) {
        if by_version != 0.0 {
            return by_version;
        }
    }
    if let (Some(at), Some(bt)) = (time_of(a), time_of(b)) {
        if at != bt {
            return (at - bt) as f64;
        }
    }
    index_of(releases, b) - index_of(releases, a)
}

/// Whether `candidate_tag` is newer than `installed_tag`. Both in the list: by version when both tags are numbered
/// the same way, else by publish date (both known), else by list order. Otherwise by the numbers in the tags; tags
/// without numbers are never "newer". The same tag is never newer (is_republished covers rolling tags).
pub fn is_newer(candidate_tag: &str, installed_tag: &str, releases: &[GhRelease]) -> bool {
    if same_tag(candidate_tag, installed_tag) {
        return false;
    }
    let ci = releases
        .iter()
        .position(|r| same_tag(&r.tag_name, candidate_tag));
    let ii = releases
        .iter()
        .position(|r| same_tag(&r.tag_name, installed_tag));
    if let (Some(ci), Some(ii)) = (ci, ii) {
        return compare_releases(&releases[ci], &releases[ii], releases) > 0.0;
    }
    let (Some(ck), Some(ik)) = (version_key(candidate_tag), version_key(installed_tag)) else {
        return false;
    };
    compare_keys(&ck, &ik) > 0.0
}

/// What PlayOut recorded about the installed release (InstalledRecomp's fields).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstalledRelease {
    pub tag: String,
    pub asset: Option<String>,
    pub download_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub published_at: Option<String>,
}

/// `{ ...hint, tag }`: the hint for picking from the release tagged `tag`.
fn hint_for(hint: &AssetHint, tag: &str) -> AssetHint {
    AssetHint {
        tag: Some(tag.to_string()),
        ..hint.clone()
    }
}

/// Whether the install is a side piece of the game (its server, an editor ...: a catalog named it by mistake) and
/// `candidate` has the game itself: then updating to it, even at the same tag, installs the game.
pub fn replaces_side_piece(
    candidate: &GhRelease,
    installed: &InstalledRelease,
    hint: &AssetHint,
) -> bool {
    let Some(asset) = installed.asset.as_deref().filter(|a| !a.is_empty()) else {
        return false;
    };
    if !is_side_piece(asset) {
        return false;
    }
    match pick_windows_asset(&candidate.assets, &hint_for(hint, &candidate.tag_name)) {
        Some(picked) => !is_side_piece(&picked.asset.name),
        None => false,
    }
}

/// Whether `candidate` is the installed tag published again with another build: projects with a rolling tag
/// ("nightly", "latest", "continuous") delete the release and create it anew. Known publish dates decide (the
/// candidate is later); an install record without one compares the Windows file of the same name by checksum, else
/// by size.
pub fn is_republished(
    candidate: &GhRelease,
    installed: &InstalledRelease,
    hint: &AssetHint,
) -> bool {
    if !same_tag(&candidate.tag_name, &installed.tag) {
        return false;
    }
    let ct = time_of(candidate);
    let it = installed
        .published_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .and_then(date_parse);
    if let (Some(ct), Some(it)) = (ct, it) {
        return ct > it;
    }
    let Some(picked) = pick_windows_asset(&candidate.assets, &hint_for(hint, &candidate.tag_name))
    else {
        return false;
    };
    let Some(asset) = installed.asset.as_deref().filter(|a| !a.is_empty()) else {
        return false;
    };
    if picked.asset.name != asset {
        return false;
    }
    let sha = sha256_from_digest(picked.asset.digest.as_deref());
    if let (Some(sha), Some(installed_sha)) =
        (sha, installed.sha256.as_deref().filter(|s| !s.is_empty()))
    {
        return sha != installed_sha.to_lowercase();
    }
    let download_bytes = installed.download_bytes.unwrap_or(0);
    picked.asset.size != 0 && download_bytes != 0 && picked.asset.size != download_bytes
}

/// The options of [`latest_release`].
#[derive(Clone, Copy, Default)]
pub struct LatestReleaseOptions<'a> {
    /// Replaces the Windows-build test (VR mods keep other files too).
    pub has_download: Option<&'a (dyn Fn(&GhRelease) -> bool + Send + Sync)>,
    /// Counts pre-releases anyway.
    pub allow_pre: Option<bool>,
}

/// The release to offer: the newest non-draft, non-pre-release one with a Windows build (pre-releases count when the
/// installed one is a pre-release). Never one older than the installed release: then None (nothing to offer). The
/// installed release itself may come back (it is the newest), so callers compare with is_newer. `opts.has_download`
/// replaces the Windows-build test (VR mods keep other files too); `opts.allow_pre` counts pre-releases anyway.
pub fn latest_release<'r>(
    releases: &'r [GhRelease],
    installed_tag: Option<&str>,
    hint: &AssetHint,
    opts: LatestReleaseOptions<'_>,
) -> Option<&'r GhRelease> {
    let installed_tag = installed_tag.filter(|t| !t.is_empty());
    let installed =
        installed_tag.and_then(|tag| releases.iter().find(|r| same_tag(&r.tag_name, tag)));
    let allow_pre = opts.allow_pre == Some(true) || installed.is_some_and(|r| r.prerelease);
    let has_download = |r: &GhRelease| -> bool {
        match opts.has_download {
            Some(test) => test(r),
            None => pick_windows_asset(&r.assets, &hint_for(hint, &r.tag_name)).is_some(),
        }
    };
    let candidates = releases.iter().filter(|r| {
        !r.draft && (allow_pre || !r.prerelease) && !not_a_release(r) && has_download(r)
    });
    // Newest: by version (a backport published later is still older), then publish date, then the host's order.
    let newest = candidates.reduce(|a, b| {
        if compare_releases(b, a, releases) > 0.0 {
            b
        } else {
            a
        }
    })?;
    if let Some(tag) = installed_tag {
        if !same_tag(&newest.tag_name, tag) && !is_newer(&newest.tag_name, tag, releases) {
            return None;
        }
    }
    Some(newest)
}

/// The project's newest release with a Windows build, whatever is installed: the newest full release, else (a
/// project that only publishes pre-releases) the newest pre-release. None = none has a Windows build.
pub fn newest_release<'r>(releases: &'r [GhRelease], hint: &AssetHint) -> Option<&'r GhRelease> {
    latest_release(releases, None, hint, LatestReleaseOptions::default()).or_else(|| {
        latest_release(
            releases,
            None,
            hint,
            LatestReleaseOptions {
                allow_pre: Some(true),
                ..Default::default()
            },
        )
    })
}

/// The pin a release chosen under Change version leaves (InstalledRecomp.pinned_tag): its tag when the project has
/// a newer release with a Windows build (the user wants to stay on the older one), else None (it is the newest, or
/// newer than the newest full release: it follows updates again).
pub fn pin_for(releases: &[GhRelease], chosen_tag: &str, hint: &AssetHint) -> Option<String> {
    let newest = newest_release(releases, hint)?;
    is_newer(&newest.tag_name, chosen_tag, releases).then(|| chosen_tag.to_string())
}

/// A release for the Updates list, with the Windows file PlayOut would download.
pub fn to_recomp_release(r: &GhRelease, hint: &AssetHint) -> RecompRelease {
    let picked = pick_windows_asset(&r.assets, &hint_for(hint, &r.tag_name));
    RecompRelease {
        tag: r.tag_name.clone(),
        name: r
            .name
            .as_deref()
            .map(js_trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&r.tag_name)
            .to_string(),
        published_at: r.published_at.clone(),
        prerelease: r.prerelease,
        notes: r.body.clone().unwrap_or_default(),
        url: r.html_url.clone(),
        asset: picked.map(|picked| RecompReleaseAsset {
            sha256: sha256_from_digest(picked.asset.digest.as_deref()),
            name: picked.asset.name,
            size: picked.asset.size,
        }),
        newest: None,
        pins: None,
    }
}

/// The README's raw-text URL and Accept header for a project.
fn readme_request(host: RecompHost, repo: &str) -> (String, IndexMap<String, String>) {
    match host {
        RecompHost::Gitlab => (
            format!(
                "https://gitlab.com/api/v4/projects/{}/repository/files/README.md/raw?ref=HEAD",
                encode_uri_component(repo)
            ),
            IndexMap::new(),
        ),
        RecompHost::Codeberg => (
            format!("https://codeberg.org/api/v1/repos/{repo}/raw/README.md"),
            IndexMap::new(),
        ),
        RecompHost::Github => {
            let mut headers = IndexMap::new();
            headers.insert(
                "Accept".to_string(),
                "application/vnd.github.raw".to_string(),
            );
            (
                format!("https://api.github.com/repos/{repo}/readme"),
                headers,
            )
        }
    }
}

/// `body.slice(0, max)` in UTF-16 code units, as JS strings count.
fn cut_utf16(body: String, max: usize) -> String {
    // UTF-8 never takes fewer bytes than UTF-16 takes units: a short text needs no counting.
    if body.len() <= max {
        return body;
    }
    let mut units = 0usize;
    for (at, c) in body.char_indices() {
        units += c.len_utf16();
        if units > max {
            // PORT-NOTE: JS would keep the first half of a character cut in two (a lone surrogate, which no
            // Rust string can hold): the whole character is left out instead.
            return body[..at].to_string();
        }
    }
    body
}

/// The project's README as Markdown (cut at 200 KB); '' when it has none or the host cannot be reached.
pub async fn fetch_readme(host: RecompHost, repo: &str, deps: &CachedFetchDeps) -> String {
    let (url, headers) = readme_request(host, repo);
    let fetched = cached_fetch(
        &url,
        deps,
        CachedFetchOptions {
            max_age_ms: README_MAX_AGE_MS,
            headers: Some(headers),
            ..Default::default()
        },
    )
    .await;
    match fetched {
        Ok(result) => cut_utf16(result.body, README_MAX_CHARS),
        Err(err) => {
            deps.log.warn(format!("README of {repo}: {err}"));
            String::new()
        }
    }
}
