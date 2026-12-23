//! The text the relay writes on GitHub: pull request titles and bodies, commit messages. Everything a suggester
//! chose is made inert first (`defuse`, `code_span`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::js;
use crate::validate::{MetadataFields, StoredFields};

/// How a field is named in a pull request's table (the field's own name when it is not listed).
fn label_of(field: &str) -> &str {
    match field {
        "title" => "Title",
        "description" => "Description",
        "shortDescription" => "Short description",
        "releaseDate" => "Release date",
        "developers" => "Developers",
        "publishers" => "Publishers",
        "genres" => "Genres",
        "tags" => "Tags",
        "localPlayers" => "Local players",
        "controls" => "Controls",
        "hltb" => "HowLongToBeat (hours)",
        "reviewScore" => "Review score",
        "difficulty" => "Difficulty",
        other => other,
    }
}

const ZWJ: &str = "\u{200d}";

static WWW_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("regex"));
static WHITESPACE_RUN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("[{}]+", js::WS)).expect("regex"));
static LINE_BREAKS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n+").expect("regex"));

/// User text made inert for GitHub: a zero-width joiner after every '@' (no @mention, so no notification), every
/// '#' (no issue reference, so no "fixes #1" closing keyword), inside '://' and after 'www' (no autolink). The
/// text still reads the same. Used on everything a suggestion carries into a PR title, PR body or commit message.
pub fn defuse(s: &str) -> String {
    let s = s
        .replace('@', &format!("@{ZWJ}"))
        .replace('#', &format!("#{ZWJ}"))
        .replace("://", &format!(":{ZWJ}//"));
    WWW_RE.replace_all(&s, format!("${{1}}{ZWJ}.")).into_owned()
}

/// One line of plain text for a PR title or commit message: defused, whitespace collapsed, at most `max` chars
/// (120 when None).
pub fn plain_text(s: &str, max: Option<usize>) -> String {
    let max = max.unwrap_or(120);
    let collapsed = WHITESPACE_RUN_RE.replace_all(s, " ");
    let one = js::trim(&collapsed);
    if js::utf16_len(one) > max {
        defuse(&format!(
            "{}...",
            js::utf16_prefix(one, max.saturating_sub(3))
        ))
    } else {
        defuse(one)
    }
}

/// Text as an inline code span for a table cell: one line, backticks swapped for ', defused, pipes escaped (a
/// table cell ends at an unescaped pipe even inside a code span; GitHub shows '\|' there as '|'). Markdown, links
/// and mentions do not render inside a code span.
pub fn code_span(text: &str) -> String {
    let replaced = LINE_BREAKS_RE.replace_all(text, " ⏎ ").replace('`', "'");
    let mut s = js::trim(&replaced).to_owned();
    if js::utf16_len(&s) > 300 {
        s = format!("{}...", js::utf16_prefix(&s, 297));
    }
    format!("`{}`", defuse(&s).replace('|', "\\|"))
}

/// Markdown for a value inside a table cell: the value as a code span, or _(none)_ (no value: None) /
/// _(empty)_.
pub fn cell(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return "_(none)_".to_owned();
    };
    let s = match v {
        Value::Array(items) => js::join(items, ", "),
        Value::Object(map) => map
            .iter()
            .map(|(k, x)| format!("{k}: {}", js::string_of(x)))
            .collect::<Vec<_>>()
            .join(", "),
        other => js::string_of(other),
    };
    if js::trim(&s).is_empty() {
        "_(empty)_".to_owned()
    } else {
        code_span(&s)
    }
}

/// `JSON.stringify(a) === JSON.stringify(b)`: the same value with its keys in the same order (a field that is
/// not there equals only another that is not there).
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => js::json_stringify(a) == js::json_stringify(b),
        _ => false,
    }
}

/// The fields whose stored value differs between before and after.
pub fn changed_fields(before: &StoredFields, after: &StoredFields) -> Vec<String> {
    let mut keys: Vec<&String> = before.keys().collect();
    for k in after.keys() {
        if !before.contains_key(k) {
            keys.push(k);
        }
    }
    let mut changed: Vec<String> = keys
        .into_iter()
        .filter(|k| !same(before.get(*k), after.get(*k)))
        .cloned()
        .collect();
    changed.sort_by(|a, b| js::compare_strings(a, b));
    changed
}

// The log of the suggestions a pull request combines (one per /suggest request, oldest first), between markers
// the relay finds again when a later suggestion for the same game updates the pull request. Suggested text
// cannot hold '<!--' (validate.rs refuses it), so no suggestion can fake a marker.
const LOG_START: &str = "<!-- playout-suggestion-log -->";
const LOG_END: &str = "<!-- /playout-suggestion-log -->";
const LOG_SEP: &str = "<!-- playout-suggestion -->";
const LOG_TRIMMED: &str = "_Older suggestions are left out._";
/// One suggestion's JSON in the log is cut after this many characters.
pub const MAX_LOG_ENTRY_CHARS: usize = 6000;
/// The log keeps its newest entries within this many characters (the body stays far below GitHub's 65,536).
pub const MAX_LOG_CHARS: usize = 24000;

/// Text (already defused) in a json fence, cut at MAX_LOG_ENTRY_CHARS.
fn json_fence(defused: &str) -> String {
    let s = if js::utf16_len(defused) > MAX_LOG_ENTRY_CHARS {
        format!(
            "{}\n... (cut)",
            js::utf16_prefix(defused, MAX_LOG_ENTRY_CHARS)
        )
    } else {
        defused.to_owned()
    };
    ["```json", &s, "```"].join("\n")
}

/// One log entry: where the suggestion came from, then the suggestion as sent. `at`: when it arrived.
pub fn log_entry(suggestion: &MetadataFields, app_version: &str, at: Option<&str>) -> String {
    // No backtick can close the fence early.
    let json =
        defuse(&js::json_stringify_pretty(&Value::Object(suggestion.clone())).replace('`', "'"));
    // `at ? ... : ''`: an empty time is none.
    let when = match at {
        Some(at) if !at.is_empty() => format!(" on {}", code_span(at)),
        _ => String::new(),
    };
    format!(
        "From PlayOut {}{when}:\n\n{}",
        code_span(app_version),
        json_fence(&json)
    )
}

/// The log entries of a pull request body, oldest first, and whether older ones were left out already.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogEntries {
    pub entries: Vec<String>,
    pub trimmed: bool,
}

static LEGACY_LOG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "<details><summary>Suggestion as sent</summary>[{}]*```json\n((?s:.*?))\n```",
        js::WS
    ))
    .expect("regex")
});
static SENT_FROM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("Sent from PlayOut (`[^`\n]{1,40}`)").expect("regex"));

/// The log entries of a pull request body this relay wrote, oldest first; for a body from before the log, its
/// one "Suggestion as sent" block. `trimmed`: older entries were left out already.
pub fn log_entries_of(body: &str) -> LogEntries {
    let start = body.find(LOG_START);
    let end = start.and_then(|start| body[start..].find(LOG_END).map(|at| start + at));
    if let (Some(start), Some(end)) = (start, end) {
        if end > start {
            let parts: Vec<&str> = body[start + LOG_START.len()..end]
                .split(LOG_SEP)
                .map(js::trim)
                .filter(|p| !p.is_empty())
                .collect();
            return LogEntries {
                entries: parts
                    .iter()
                    .filter(|p| **p != LOG_TRIMMED)
                    .map(|p| (*p).to_owned())
                    .collect(),
                trimmed: parts.contains(&LOG_TRIMMED),
            };
        }
    }
    let Some(legacy) = LEGACY_LOG_RE.captures(body) else {
        return LogEntries::default();
    };
    let version = SENT_FROM_RE
        .captures(body)
        .map_or("(earlier version)", |m| m.get(1).map_or("", |v| v.as_str()));
    LogEntries {
        entries: vec![format!(
            "From PlayOut {version}:\n\n{}",
            json_fence(legacy.get(1).map_or("", |m| m.as_str()))
        )],
        trimmed: false,
    }
}

/// What `pr_body` writes about.
#[derive(Debug, Clone, Default)]
pub struct PrBodyOptions {
    pub key: String,
    pub title: String,
    pub before: StoredFields,
    pub after: StoredFields,
    pub suggestion: MetadataFields,
    pub app_version: String,
    pub is_new_file: bool,
    /// When this suggestion arrived (shown in its log entry).
    pub at: Option<String>,
    /// The log entries of the pull request this suggestion updates, oldest first.
    pub earlier: Option<Vec<String>>,
    pub earlier_trimmed: Option<bool>,
}

/// The pull request body: a table of the changed fields, then the log of the suggestions as sent (`earlier`,
/// from `log_entries_of`, then this one). Every value the suggester chose sits in a code span or a code block and
/// is defused: no mentions, links or closing keywords.
pub fn pr_body(opts: &PrBodyOptions) -> String {
    let changed = changed_fields(&opts.before, &opts.after);
    let rows = changed.iter().map(|k| {
        format!(
            "| {} | {} | {} |",
            label_of(k),
            cell(opts.before.get(k)),
            cell(opts.after.get(k))
        )
    });
    let mut log: Vec<String> = opts.earlier.clone().unwrap_or_default();
    log.push(log_entry(
        &opts.suggestion,
        &opts.app_version,
        opts.at.as_deref(),
    ));
    let mut trimmed = opts.earlier_trimmed.unwrap_or(false);
    let size = |log: &[String]| {
        log.iter()
            .map(|e| js::utf16_len(e) + LOG_SEP.len() + 2)
            .sum::<usize>()
    };
    while log.len() > 1 && size(&log) > MAX_LOG_CHARS {
        log.remove(0);
        trimmed = true;
    }
    let combined = log.len() > 1 || trimmed;
    let mut entries: Vec<&str> = Vec::new();
    if trimmed {
        entries.push(LOG_TRIMMED);
    }
    entries.extend(log.iter().map(String::as_str));
    let mut lines: Vec<String> = vec![
        format!(
            "Suggested metadata change for {} ({}{}).",
            cell(Some(&Value::String(opts.title.clone()))),
            code_span(&format!("games/{}.json", opts.key)),
            if opts.is_new_file { ", new file" } else { "" }
        ),
        String::new(),
        "| Field | Current cloud value | Suggested |".to_owned(),
        "| --- | --- | --- |".to_owned(),
    ];
    lines.extend(rows);
    lines.extend([
        String::new(),
        if combined {
            format!("<details><summary>Suggestions as sent ({}, oldest first)</summary>", log.len())
        } else {
            "<details><summary>Suggestion as sent</summary>".to_owned()
        },
        String::new(),
        LOG_START.to_owned(),
        String::new(),
        entries.join(&format!("\n\n{LOG_SEP}\n\n")),
        String::new(),
        LOG_END.to_owned(),
        String::new(),
        "</details>".to_owned(),
        String::new(),
        format!(
            "Sent from PlayOut {} through the metadata relay.{} Merge to approve, close to reject.",
            code_span(&opts.app_version),
            if combined {
                " Later suggestions for this game update this pull request; the table compares them all with the current cloud value."
            } else {
                ""
            }
        ),
    ]);
    lines.join("\n")
}

/// What `recomp_pr_body` writes about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecompPrBodyOptions {
    /// "owner/repo" as GitHub spells it.
    pub repo: String,
    pub path: String,
    pub game: String,
    pub system_id: String,
    pub blurb: String,
    pub archived: bool,
    pub fork: bool,
    pub app_version: String,
    pub at: String,
}

/// The pull request body of a recompilation suggestion (/suggest-recomp): what the user said of it (game,
/// console, one line) and what GitHub says of its repository. Every value someone else chose (the user's text,
/// the repository's name) sits in a code span and is defused: no mentions, links or closing keywords.
pub fn recomp_pr_body(opts: &RecompPrBodyOptions) -> String {
    let mut lines: Vec<String> = vec![
        format!(
            "Suggested recompilation for PlayOut's Recompilations browser ({}, new file).",
            code_span(&opts.path)
        ),
        String::new(),
        "| | |".to_owned(),
        "| --- | --- |".to_owned(),
        format!(
            "| Repository | {} |",
            code_span(&format!("github.com/{}", opts.repo))
        ),
        format!(
            "| Game | {} |",
            cell(Some(&Value::String(opts.game.clone())))
        ),
        format!(
            "| Console (PlayOut system id) | {} |",
            code_span(&opts.system_id)
        ),
        format!(
            "| About | {} |",
            cell(Some(&Value::String(opts.blurb.clone())))
        ),
        String::new(),
    ];
    let mut warnings: Vec<String> = Vec::new();
    if opts.archived {
        warnings.push(
            "- **Archived:** the repository is read-only; it gets no more releases.".to_owned(),
        );
    }
    if opts.fork {
        warnings.push("- **Fork:** the repository is a fork of another one.".to_owned());
    }
    if !warnings.is_empty() {
        lines.extend(warnings);
        lines.push(String::new());
    }
    lines.push("The relay checked that the repository is public and has a release with a download; PlayOut checked that the release has a Windows download. Edit the game or the console on this branch if they are wrong.".to_owned());
    lines.push(String::new());
    lines.push(format!(
        "Sent from PlayOut {} on {} through the metadata relay. Merge to approve, close to reject.",
        code_span(&opts.app_version),
        code_span(&opts.at)
    ));
    lines.join("\n")
}
