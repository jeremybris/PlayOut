// The recompilations the user added in the browser (RecompBrowser's Add): userData/recomp-added.json
// { version: 1, entries: AddedRecomp[] }, written atomically. Kept out of recomps.json on purpose: its parser
// (state.rs parse_recomp_manifest) keeps only the fields it knows, so an older PlayOut would drop them when it saves.
// Whatever the file holds is reduced to valid entries; a damaged one is dropped, never an exception.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use playout_shared::recomp::{AddedRecomp, AddedRecompState, RecompHost};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::catalog::{repo_key, GITHUB_OWNER_RE, GITHUB_REPO_RE};
use super::consoles::is_recomp_console;
use crate::favorites::favorites_file::without_lone_surrogates;
use crate::game_database::files::date_parse_ms;

pub const ADDED_FILE: &str = "recomp-added.json";
/// At most this many added recompilations are kept (the newest).
pub const MAX_ADDED: usize = 500;
pub const MAX_GAME_CHARS: usize = 200;
pub const MAX_BLURB_CHARS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AddedFile {
    /// Always 1.
    pub version: u32,
    pub entries: Vec<AddedRecomp>,
}

/// What [`one_line`] takes for the TS `unknown`: text, or a value that may hold text (anything else is no text).
pub trait OneLineText {
    /// The text when it is a string.
    fn text(&self) -> Option<&str>;
}

impl OneLineText for str {
    fn text(&self) -> Option<&str> {
        Some(self)
    }
}

impl OneLineText for String {
    fn text(&self) -> Option<&str> {
        Some(self)
    }
}

impl OneLineText for Value {
    fn text(&self) -> Option<&str> {
        self.as_str()
    }
}

impl<T: OneLineText + ?Sized> OneLineText for &T {
    fn text(&self) -> Option<&str> {
        (**self).text()
    }
}

impl<T: OneLineText> OneLineText for Option<T> {
    fn text(&self) -> Option<&str> {
        self.as_ref().and_then(OneLineText::text)
    }
}

fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

/// JS `\s` (the `regex` crate's differs: it has U+0085 and lacks U+FEFF).
const JS_SPACE: &str = r"\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

static CONTROL_RUNS: LazyLock<Regex> = LazyLock::new(|| re(r"[\x00-\x1f\x7f]+"));
static SPACE_RUNS: LazyLock<Regex> = LazyLock::new(|| re(&format!("[{JS_SPACE}]+")));

/// One line of plain text, at most `max` characters; '' when there is none.
pub fn one_line(text: impl OneLineText, max: usize) -> String {
    let Some(text) = text.text() else {
        return String::new();
    };
    let flat = CONTROL_RUNS.replace_all(text, " ");
    let flat = SPACE_RUNS.replace_all(&flat, " ");
    // Only U+0020 is left of the white space, so this is the TS trim().
    let flat = flat.trim_matches(' ');
    // Lengths and the cut are in UTF-16 units, as in JS.
    let units: Vec<u16> = flat.encode_utf16().collect();
    if units.len() > max {
        // PORT-NOTE: a cut through a surrogate pair leaves a lone surrogate in JS; here it becomes U+FFFD.
        let cut = String::from_utf16_lossy(&units[..max.saturating_sub(1)]);
        format!("{}…", cut.trim_end_matches(' '))
    } else {
        flat.to_string()
    }
}

static PR_URL: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"^https://github\.com/[^{JS_SPACE}]{{1,300}}$")));

/// A stored entry, or None when it is not a valid one.
pub fn parse_added_entry(raw: &Value) -> Option<AddedRecomp> {
    let raw = raw.as_object()?;
    let repo = raw.get("repo").and_then(Value::as_str).unwrap_or("");
    let parts: Vec<&str> = repo.split('/').collect();
    let owner = parts.first().copied().unwrap_or("");
    let name = parts.get(1).copied().unwrap_or("");
    if parts.len() != 2 || !GITHUB_OWNER_RE.is_match(owner) || !GITHUB_REPO_RE.is_match(name) {
        return None;
    }
    if name == "." || name == ".." {
        return None;
    }
    let id = repo_key(RecompHost::Github, repo);
    if raw.get("id").and_then(Value::as_str) != Some(id.as_str()) {
        return None;
    }
    let game = one_line(raw.get("game"), MAX_GAME_CHARS);
    let system_id = raw.get("systemId").and_then(Value::as_str)?;
    if game.is_empty() || !is_recomp_console(system_id) {
        return None;
    }
    let added_at = match raw.get("addedAt").and_then(Value::as_str) {
        Some(at) if date_parse_ms(at).is_some() => at.to_string(),
        // new Date(0).toISOString()
        _ => "1970-01-01T00:00:00.000Z".to_string(),
    };
    let state = raw
        .get("state")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<AddedRecompState>().ok())
        .unwrap_or(AddedRecompState::Local);
    let blurb = one_line(raw.get("blurb"), MAX_BLURB_CHARS);
    let pr_url = raw
        .get("prUrl")
        .and_then(Value::as_str)
        .filter(|url| PR_URL.is_match(url))
        .map(str::to_string);
    // Only an add that stayed on this PC carries why it was refused.
    let refused = if state == AddedRecompState::Local {
        one_line(raw.get("refused"), 300)
    } else {
        String::new()
    };
    let stars = raw
        .get("stars")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        // Math.round
        .map(|n| (n + 0.5).floor() as u64);
    let license = raw
        .get("license")
        .and_then(Value::as_str)
        .filter(|l| l.encode_utf16().count() <= 100)
        .map(str::to_string);
    Some(AddedRecomp {
        id,
        repo: repo.to_string(),
        game,
        system_id: system_id.to_string(),
        blurb: Some(blurb).filter(|b| !b.is_empty()),
        stars,
        license,
        archived: (raw.get("archived") == Some(&Value::Bool(true))).then_some(true),
        fork: (raw.get("fork") == Some(&Value::Bool(true))).then_some(true),
        added_at,
        state,
        pr_url,
        refused: Some(refused).filter(|r| !r.is_empty()),
    })
}

pub fn parse_added_file(text: &str) -> AddedFile {
    let empty = || AddedFile {
        version: 1,
        entries: Vec::new(),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // PORT-NOTE: JSON.parse takes half a surrogate pair (a blurb the TS one_line cut in the middle of an emoji, as
    // JSON.stringify writes it); serde_json refuses the whole text, which would lose every entry. It is read as U+FFFD.
    let Ok(raw) = serde_json::from_str::<Value>(text)
        .or_else(|_| serde_json::from_str::<Value>(&without_lone_surrogates(text)))
    else {
        return empty();
    };
    let mut out: Vec<AddedRecomp> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let items = raw
        .as_object()
        .and_then(|o| o.get("entries"))
        .and_then(Value::as_array);
    for item in items.into_iter().flatten() {
        let Some(e) = parse_added_entry(item) else {
            continue;
        };
        if !seen.insert(e.id.clone()) {
            continue;
        }
        out.push(e);
    }
    AddedFile {
        version: 1,
        entries: newest(out),
    }
}

/// `list.slice(-MAX_ADDED)`.
fn newest(mut list: Vec<AddedRecomp>) -> Vec<AddedRecomp> {
    if list.len() > MAX_ADDED {
        list.drain(..list.len() - MAX_ADDED);
    }
    list
}

/// The added recompilations in `dir` (userData); empty when there is no file or it cannot be read.
pub async fn read_added(dir: &Path) -> Vec<AddedRecomp> {
    match tokio::fs::read(dir.join(ADDED_FILE)).await {
        // Bytes that are not UTF-8 become U+FFFD, as Node's 'utf8' reads them.
        Ok(bytes) => parse_added_file(&String::from_utf8_lossy(&bytes)).entries,
        Err(_) => Vec::new(),
    }
}

/// Write the list (atomically: a temp file renamed over the old one).
pub async fn write_added(dir: &Path, entries: &[AddedRecomp]) -> anyhow::Result<()> {
    let file = dir.join(ADDED_FILE);
    tokio::fs::create_dir_all(dir).await?;
    let mut tmp = file.clone().into_os_string();
    tmp.push(".tmp");
    let body = AddedFile {
        version: 1,
        entries: newest(entries.to_vec()),
    };
    // serde_json's pretty form is JSON.stringify(body, null, 2).
    let text = format!("{}\n", serde_json::to_string_pretty(&body)?);
    tokio::fs::write(&tmp, text).await?;
    tokio::fs::rename(&tmp, &file).await?;
    Ok(())
}

/// The list with `entry` in it (replacing the one of the same id, moved to the end).
pub fn with_added(entries: &[AddedRecomp], entry: AddedRecomp) -> Vec<AddedRecomp> {
    let mut list: Vec<AddedRecomp> = entries
        .iter()
        .filter(|e| e.id != entry.id)
        .cloned()
        .collect();
    list.push(entry);
    newest(list)
}

/// Tags, script URLs and control characters (the metadata repository's check refuses them).
static UNSAFE_TEXT: LazyLock<[Regex; 4]> = LazyLock::new(|| {
    [
        re(r"<[a-zA-Z/!?]"),
        re(&format!("(?i-u:javascript)[{JS_SPACE}]*:")),
        re(&format!("(?i-u:vbscript)[{JS_SPACE}]*:")),
        re(&format!(
            "(?i-u:data)[{JS_SPACE}]*:[{JS_SPACE}]*(?i-u:text/html)"
        )),
    ]
});

/// Whether `text` is plain text the metadata repository takes (no HTML, no script URLs).
pub fn is_plain_line(text: &str) -> bool {
    !UNSAFE_TEXT.iter().any(|re| re.is_match(text))
}
