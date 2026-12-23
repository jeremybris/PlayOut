// Checking a GitHub repository before it is added to the Recompilations browser (RecompBrowser's Add → Check): one
// pass per press, never retried. In turn: the link is read (parse_github_url), the repository is asked for (public,
// not disabled; the name GitHub spells it with now is the one used from then on; archived and forks are allowed, with
// a warning), it must not be listed already (a catalog, PlayOut's list or the user's own adds), and its releases must
// have a Windows download (the same pick an install makes). Nothing is downloaded or run. GitHub is read without
// signing in (the owner's metadata token is never used for this).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::StreamExt;
use tokio::time::Instant;

use chrono::{Local, TimeZone};
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::i18n::TranslateVars;
use playout_shared::recomp::{
    RecompHost, RecompRepoAsset, RecompRepoCheck, RecompRepoCheckOk, RecompRepoCheckRefused,
    RecompRepoConsole, RecompRepoRefusal,
};
use playout_shared::translate_vars;
use regex::Regex;
use serde_json::Value;

use super::added::{one_line, MAX_BLURB_CHARS, MAX_GAME_CHARS};
use super::assets::{pick_windows_asset, AssetHint};
use super::catalog::{parse_github_url, repo_key};
use super::consoles::{origin_display_name, RECOMP_CONSOLE_IDS};
use super::http_cache::{
    CachedFetchDeps, Fetch, FetchFailed, FetchMethod, FetchRequest, FetchResponse, Headers,
    RECOMP_USER_AGENT,
};
use super::releases::{
    fetch_releases as real_fetch_releases, newest_release, GhRelease, RepoNotFound,
};
use crate::i18n::t_main;

/// releases.rs `fetch_releases` for one repository (host, "owner/repo") through the cache: the seam the tests answer.
pub type FetchReleasesFn = Arc<
    dyn for<'a> Fn(
            RecompHost,
            &'a str,
            &'a CachedFetchDeps,
        ) -> BoxFuture<'a, anyhow::Result<Vec<GhRelease>>>
        + Send
        + Sync,
>;

pub struct RepoCheckDeps {
    pub cache: CachedFetchDeps,
    /// Default: `reqwest`. Asked once, under the check's 30 second limit.
    pub fetch: Option<Fetch>,
    pub fetch_releases: Option<FetchReleasesFn>,
    /// The recompilation already listed for this repository id (a catalog, PlayOut's list, the user's adds), else None.
    pub listed: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

/// Words a repository's name carries that are not the game's ("Zelda64Recomp" → "Zelda64").
static NOT_THE_GAME: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i-u)\b(?:recomp(?:iled|ilation)?|decomp(?:iled|ilation)?|port|pc|native|windows|win(?:32|64)?|source|src|reverse|re|engine|remake)\b",
    )
});
static GIT_ENDING: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.git$"));
static CAMEL_CASE: LazyLock<Regex> = LazyLock::new(|| re(r"([a-z0-9])([A-Z])"));
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[-_.]+"));
/// JS `\s+`.
static SPACE_RUNS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"[\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]+",
    )
});

/// The game a repository is probably of, from its name: words split, project words left out.
pub fn guess_game(repo_name: &str) -> String {
    let words = GIT_ENDING.replace(repo_name, "");
    let words = CAMEL_CASE.replace_all(&words, "${1} ${2}");
    let words = SEPARATORS.replace_all(&words, " ");
    let words = NOT_THE_GAME.replace_all(&words, " ");
    let words = SPACE_RUNS.replace_all(&words, " ");
    // Only U+0020 is left of the white space, so this is the TS trim().
    let words = words.trim_matches(' ');
    let game = if words.is_empty() { repo_name } else { words };
    // game.charAt(0).toUpperCase() + game.slice(1): the first UTF-16 unit, so a character outside the BMP stays.
    let mut chars = game.chars();
    let capitalised = match chars.next() {
        Some(first) if first.len_utf16() == 1 => {
            first.to_uppercase().chain(chars).collect::<String>()
        }
        _ => game.to_string(),
    };
    one_line(capitalised, MAX_GAME_CHARS)
}

fn refuse(
    reason: RecompRepoRefusal,
    vars: Option<TranslateVars>,
    existing_id: Option<String>,
) -> RecompRepoCheck {
    let vars = vars.unwrap_or_default();
    RecompRepoCheck::Refused(RecompRepoCheckRefused {
        reason,
        message: t_main(&format!("mainRecomp.add.{}", reason.as_str()), Some(&vars)),
        existing_id: existing_id.filter(|id| !id.is_empty()),
    })
}

/// JS `String.prototype.trim`: white space and line terminators, U+FEFF among them.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '\u{9}'..='\u{d}'
                | ' '
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

/// JS `Number(text)`: white space around it ignored, '' is 0, decimal, hex, octal and binary literals and
/// "Infinity"; anything else is NaN.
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
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|p| t.strip_prefix(p)) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |n, c| {
                n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    // Rust's parser also reads "inf", "nan" and "infinity": only a decimal literal goes to it.
    if !t
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        || !t.bytes().any(|b| b.is_ascii_digit())
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// "14:05" for GitHub's x-ratelimit-reset (seconds), or '' when it did not say.
fn reset_time(res: Option<&FetchResponse>) -> String {
    let reset = js_number(
        &res.and_then(|res| res.headers.get("x-ratelimit-reset"))
            .unwrap_or_default(),
    );
    if !reset.is_finite() || reset <= 0.0 {
        return String::new();
    }
    let ms = reset * 1000.0;
    // A Date holds ±8.64e15 ms; past that it is invalid.
    if ms.abs() > 8.64e15 {
        return String::new();
    }
    match Local.timestamp_millis_opt(ms.trunc() as i64).single() {
        Some(at) => playout_shared::metadata_cloud::locale_clock_time(&at, None),
        None => String::new(),
    }
}

fn is_rate_limited(res: &FetchResponse) -> bool {
    res.status == 429
        || (res.status == 403 && res.headers.get("x-ratelimit-remaining").as_deref() == Some("0"))
}

/// The consoles the dialog offers, with their names (RECOMP_CONSOLE_IDS, 'other' last).
pub fn recomp_consoles() -> Vec<RecompRepoConsole> {
    RECOMP_CONSOLE_IDS
        .iter()
        .map(|id| {
            let id = id.to_string();
            RecompRepoConsole {
                name: origin_display_name(&id),
                id,
            }
        })
        .collect()
}

/// JS `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())
});

/// The TS global `fetch`: one GET through `reqwest`.
fn real_fetch(request: FetchRequest) -> BoxFuture<'static, anyhow::Result<FetchResponse>> {
    async move {
        let client = CLIENT.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut builder = match request.method {
            FetchMethod::Get => client.get(&request.url),
            FetchMethod::Head => client.head(&request.url),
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

/// `AbortSignal.timeout(30_000)`: the whole check of the repository, its body included.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// releases.rs fetch_releases, as a [`FetchReleasesFn`] is called.
fn default_fetch_releases<'a>(
    host: RecompHost,
    repo: &'a str,
    cache: &'a CachedFetchDeps,
) -> BoxFuture<'a, anyhow::Result<Vec<GhRelease>>> {
    async move { real_fetch_releases(host, repo, cache, Default::default()).await }.boxed()
}

/// Check `input` (a link or "owner/repo") for the browser's Add.
pub async fn check_recomp_repo(input: &str, deps: &RepoCheckDeps) -> RecompRepoCheck {
    let ghref = match parse_github_url(input) {
        Ok(ghref) => ghref,
        Err(error) => return refuse(error, None, None),
    };
    let url = format!(
        "https://api.github.com/repos/{}/{}",
        encode_uri_component(&ghref.owner),
        encode_uri_component(&ghref.repo)
    );
    let mut headers: IndexMap<String, String> = IndexMap::new();
    headers.insert("User-Agent".into(), RECOMP_USER_AGENT.to_string());
    headers.insert("Accept".into(), "application/vnd.github+json".into());
    headers.insert("X-GitHub-Api-Version".into(), "2022-11-28".into());
    let request = FetchRequest {
        url,
        method: FetchMethod::Get,
        headers,
    };
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let asked = match &deps.fetch {
        Some(fetch) => fetch(request),
        None => real_fetch(request),
    };
    let fetched = match tokio::time::timeout_at(deadline, asked).await {
        Ok(fetched) => fetched,
        Err(_) => Err(anyhow::anyhow!("The operation was aborted due to timeout")),
    };
    let mut res = match fetched {
        Ok(res) => res,
        Err(err) => {
            return refuse(
                RecompRepoRefusal::Failed,
                Some(translate_vars! { "error" => err.to_string() }),
                None,
            )
        }
    };
    if is_rate_limited(&res) {
        let time = reset_time(Some(&res));
        let time = if time.is_empty() {
            "—".to_string()
        } else {
            time
        };
        return refuse(
            RecompRepoRefusal::RateLimited,
            Some(translate_vars! { "time" => time }),
            None,
        );
    }
    if res.status == 404 || res.status == 451 {
        return refuse(RecompRepoRefusal::NotFound, None, None);
    }
    if !res.ok() {
        return refuse(
            RecompRepoRefusal::Failed,
            Some(translate_vars! { "error" => format!("GitHub {}", res.status) }),
            None,
        );
    }
    // res.json(): a body that does not arrive (or not in time) is one that is not JSON.
    // PORT-NOTE: a body of JSON `null` made the TS throw out of the check (a property read of null); it is refused
    // here like any other body that is not the repository's JSON.
    let body = match tokio::time::timeout_at(deadline, res.text()).await {
        Ok(Ok(body)) => Some(body),
        _ => None,
    };
    let info: Value = match body.map(|body| serde_json::from_str::<Value>(&body)) {
        Some(Ok(info)) if !info.is_null() => info,
        _ => {
            return refuse(
                RecompRepoRefusal::Failed,
                Some(translate_vars! { "error" => "GitHub did not answer with JSON" }),
                None,
            )
        }
    };
    let full_name = info.get("full_name").and_then(Value::as_str).unwrap_or("");
    let visibility_public = match info.get("visibility") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_str() == Some("public"),
    };
    let is_public = info.get("private") == Some(&Value::Bool(false)) && visibility_public;
    if !is_public || info.get("disabled") == Some(&Value::Bool(true)) {
        return refuse(RecompRepoRefusal::NotFound, None, None);
    }
    let Ok(canonical) = parse_github_url(full_name) else {
        return refuse(RecompRepoRefusal::NotFound, None, None);
    };
    let repo = format!("{}/{}", canonical.owner, canonical.repo);
    let id = repo_key(RecompHost::Github, &repo);
    if let Some(listed) = (deps.listed)(&id).filter(|listed| !listed.is_empty()) {
        return refuse(
            RecompRepoRefusal::AlreadyListed,
            Some(translate_vars! { "repo" => repo }),
            Some(listed),
        );
    }

    let fetched = match &deps.fetch_releases {
        Some(fetch_releases) => fetch_releases(RecompHost::Github, &repo, &deps.cache).await,
        None => default_fetch_releases(RecompHost::Github, &repo, &deps.cache).await,
    };
    let releases: Vec<GhRelease> = match fetched {
        Ok(releases) => releases,
        Err(err) => {
            if err.downcast_ref::<RepoNotFound>().is_some() {
                return refuse(RecompRepoRefusal::NotFound, None, None);
            }
            if err
                .downcast_ref::<FetchFailed>()
                .is_some_and(|failed| failed.rate_limited)
            {
                return refuse(
                    RecompRepoRefusal::RateLimited,
                    Some(translate_vars! { "time" => "—" }),
                    None,
                );
            }
            return refuse(
                RecompRepoRefusal::Failed,
                Some(translate_vars! { "error" => err.to_string() }),
                None,
            );
        }
    };
    if !releases.iter().any(|r| !r.draft) {
        return refuse(RecompRepoRefusal::NoReleases, None, None);
    }
    let no_pattern = AssetHint::default();
    let Some(newest) = newest_release(&releases, &no_pattern) else {
        return refuse(RecompRepoRefusal::NoWindows, None, None);
    };
    let Some(picked) = pick_windows_asset(
        &newest.assets,
        &AssetHint {
            pattern: None,
            tag: Some(newest.tag_name.clone()),
            ..AssetHint::default()
        },
    ) else {
        return refuse(RecompRepoRefusal::NoWindows, None, None);
    };

    let description = one_line(info.get("description"), MAX_BLURB_CHARS);
    let license = info.get("license");
    let license_name = match license
        .and_then(|l| l.get("spdx_id"))
        .and_then(Value::as_str)
    {
        Some(spdx) if spdx != "NOASSERTION" => Some(spdx),
        _ => license.and_then(|l| l.get("name")).and_then(Value::as_str),
    };
    RecompRepoCheck::Ok(RecompRepoCheckOk {
        id,
        repo_url: format!("https://github.com/{repo}"),
        repo,
        description,
        stars: info
            .get("stargazers_count")
            .and_then(Value::as_f64)
            .filter(|n| *n >= 0.0)
            .map(|n| n as u64),
        license: license_name.filter(|name| !name.is_empty()).map(|name| {
            // name.slice(0, 100), in UTF-16 units.
            let units: Vec<u16> = name.encode_utf16().take(100).collect();
            String::from_utf16_lossy(&units)
        }),
        archived: info.get("archived") == Some(&Value::Bool(true)),
        fork: info.get("fork") == Some(&Value::Bool(true)),
        tag: newest.tag_name.clone(),
        asset: RecompRepoAsset {
            name: picked.asset.name.clone(),
            size: picked.asset.size,
        },
        game: guess_game(&canonical.repo),
        consoles: recomp_consoles(),
    })
}
