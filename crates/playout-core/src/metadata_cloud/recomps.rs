//! PlayOut's own list of recompilations (all.json `recomps`, built from the metadata repository's recomps/*.json):
//! recompilations someone added in the browser and the owner approved. Read strictly: a row is kept only when its id,
//! page and repository agree, its console is one PlayOut knows and its text is plain and short; anything else is
//! dropped without a word (an older or a damaged all.json never breaks the browser).
use std::collections::HashSet;
use std::sync::LazyLock;

use playout_shared::recomp::{CloudRecomp, RecompHost};
use regex::Regex;
use serde_json::Value;

use crate::game_database::files::date_parse_ms;
use crate::recomp::catalog::{repo_key, GITHUB_OWNER_RE, GITHUB_REPO_RE};
use crate::recomp::consoles::is_recomp_console;

/// At most this many recompilations are read from all.json.
pub const MAX_CLOUD_RECOMPS: usize = 5000;
pub const CLOUD_RECOMP_GAME_MAX: usize = 200;
pub const CLOUD_RECOMP_BLURB_MAX: usize = 500;

/// JavaScript's `\s` (the `regex` crate's own `\s` leaves U+FEFF out and takes U+0085 in).
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// Tags, script URLs and control characters: never shown (the repository's check refuses them too).
///
/// The words are matched without case over ASCII only (`(?i-u:...)`), as a JavaScript regex without the `u` flag
/// does: 'ſ' is not an 's' and the Kelvin sign is not a 'k'.
static UNSAFE_TEXT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"<[a-zA-Z/!?]".to_string(),
        format!(r"(?i-u:javascript){JS_SPACE}*:"),
        format!(r"(?i-u:vbscript){JS_SPACE}*:"),
        format!(r"(?i-u:data){JS_SPACE}*:{JS_SPACE}*(?i-u:text/html)"),
        r"[\x00-\x1f\x7f]".to_string(),
    ]
    .iter()
    .map(|re| Regex::new(re).expect("UNSAFE_TEXT is a valid pattern"))
    .collect()
});

pub fn is_safe_line(s: &str) -> bool {
    !UNSAFE_TEXT.iter().any(|re| re.is_match(s))
}

/// JavaScript's `String.prototype.trim`: white space and line terminators, U+FEFF included (Rust's `trim` leaves
/// U+FEFF and takes U+0085).
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// A string's `length` in JavaScript (UTF-16 code units).
pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `systemId` when it is a string naming one of RECOMP_CONSOLE_IDS (`isRecompConsole(raw.systemId)`).
pub(crate) fn recomp_console_of(system_id: Option<&Value>) -> Option<&str> {
    system_id
        .and_then(Value::as_str)
        .filter(|id| is_recomp_console(id))
}

/// "owner/repo" when `repo` is one GitHub could have, else None.
pub fn github_repo_of(repo: &Value) -> Option<String> {
    let repo = repo.as_str()?;
    let parts: Vec<&str> = repo.split('/').collect();
    let [owner, name] = parts[..] else {
        return None;
    };
    if !GITHUB_OWNER_RE.is_match(owner)
        || !GITHUB_REPO_RE.is_match(name)
        || name == "."
        || name == ".."
    {
        return None;
    }
    Some(repo.to_string())
}

/// One row of all.json `recomps`, or None when it is not a valid one.
pub fn parse_cloud_recomp(raw: &Value) -> Option<CloudRecomp> {
    let raw = raw.as_object()?;
    let repo = github_repo_of(raw.get("repo").unwrap_or(&Value::Null))?;
    let id = raw.get("id").and_then(Value::as_str)?;
    if id != repo_key(RecompHost::Github, &repo) {
        return None;
    }
    let repo_url = raw.get("repoUrl").and_then(Value::as_str)?;
    if repo_url != format!("https://github.com/{repo}") {
        return None;
    }
    let system_id = recomp_console_of(raw.get("systemId"))?;
    let game = raw
        .get("game")
        .and_then(Value::as_str)
        .map(js_trim)
        .unwrap_or("");
    if game.is_empty() || utf16_len(game) > CLOUD_RECOMP_GAME_MAX || !is_safe_line(game) {
        return None;
    }
    let mut blurb = "";
    // `raw.blurb !== undefined`: a blurb that is there has to be text (a null one refuses the row).
    if let Some(value) = raw.get("blurb") {
        blurb = js_trim(value.as_str()?);
        if utf16_len(blurb) > CLOUD_RECOMP_BLURB_MAX || !is_safe_line(blurb) {
            return None;
        }
    }
    let added_at = raw
        .get("addedAt")
        .and_then(Value::as_str)
        .filter(|at| utf16_len(at) <= 64 && date_parse_ms(at).is_some())
        .map(str::to_string);
    Some(CloudRecomp {
        id: id.to_string(),
        repo,
        repo_url: repo_url.to_string(),
        game: game.to_string(),
        system_id: system_id.to_string(),
        blurb: blurb.to_string(),
        added_at,
    })
}

/// all.json's `recomps` (or a cached copy of it): the valid rows, each id once, at most MAX_CLOUD_RECOMPS.
pub fn parse_cloud_recomps(raw: &Value) -> Vec<CloudRecomp> {
    let Some(rows) = raw.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<CloudRecomp> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        if out.len() >= MAX_CLOUD_RECOMPS {
            break;
        }
        let Some(r) = parse_cloud_recomp(row) else {
            continue;
        };
        if !seen.insert(r.id.clone()) {
            continue;
        }
        out.push(r);
    }
    out
}

/// The metadata repository's file of a recompilation: recomps/<owner>__<repo>.json, lower case.
pub fn recomp_file_path(repo: &str) -> String {
    format!(
        "recomps/{}.json",
        repo.replacen('/', "__", 1).to_lowercase()
    )
}
