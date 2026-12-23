//! A ReXGlue recompilation's own achievement metadata, when it ships one: achievements.toml, an [[achievements]]
//! table per achievement (id, label, description, unachieved_description, gamerscore, flags). The runtime lays it
//! over the table in the game's executable: an entry replaces the one with the same id, or is added
//! (merge_achievements). Where it is looked for follows the runtime's own lookup beside the game's data folder
//! (ReXGlue, BSD-3-Clause: title_state.cpp FindMetadataPath): <root>\metadata, <root's parent>\metadata, then <root>
//! itself.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::fsx;
use super::xdbf::XdbfAchievement;
use crate::util::text::js_trim;

/// An achievements.toml bigger than this is not read (a real one is a few kilobytes).
pub const MAX_TOML: u64 = 4 * 1024 * 1024;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

// JS `.` is any character but a line terminator; JS `\s` also takes the BOM.
static ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\\(u[0-9a-fA-F]{4}|U[0-9a-fA-F]{8}|[^\n\r\x{2028}\x{2029}])"));
static BASIC_STRING: LazyLock<Regex> =
    LazyLock::new(|| re(r#"^"((?:[^"\\]|\\[^\n\r\x{2028}\x{2029}])*)""#));
static LITERAL_STRING: LazyLock<Regex> = LazyLock::new(|| re(r"^'([^']*)'"));
static NUMBER_COMMENT: LazyLock<Regex> =
    LazyLock::new(|| re(r"[\s\x{FEFF}]*#[^\n\r\x{2028}\x{2029}]*$"));
static DECIMAL: LazyLock<Regex> = LazyLock::new(|| re(r"^[+-]?[0-9]+$"));
static HEX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^0x[0-9a-f]+$"));
static LINE_JOIN: LazyLock<Regex> = LazyLock::new(|| re(r"\\[ \t]*\n[\s\x{FEFF}]*"));
static TABLE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\[\[[\s\x{FEFF}]*achievements[\s\x{FEFF}]*\]\]"));
static KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([A-Za-z0-9_]+)[\s\x{FEFF}]*=[\s\x{FEFF}]*([^\n\r\x{2028}\x{2029}]*)$"));

/// A basic string's escapes.
fn unescape(s: &str) -> String {
    // UTF-16, as the TypeScript's strings are: an escaped surrogate pair (`\uD83D\uDE00`) is one character.
    let mut out: Vec<u16> = Vec::with_capacity(s.len());
    let mut from = 0usize;
    for caps in ESCAPE.captures_iter(s) {
        let Some(whole) = caps.get(0) else {
            continue;
        };
        out.extend(s[from..whole.start()].encode_utf16());
        from = whole.end();
        let e = &caps[1];
        if e.len() > 1 && (e.starts_with('u') || e.starts_with('U')) {
            // PORT-NOTE: the TypeScript's String.fromCodePoint threw on a value past U+10FFFF (which failed the
            // whole read), and kept a lone half of a surrogate pair; neither is a character, so both are the
            // replacement character here. It threw as well on a `\u` not followed by its hex digits, which is kept
            // as a plain `u` here (the `other` arm below).
            let code = u32::from_str_radix(&e[1..], 16).unwrap_or(u32::MAX);
            match u16::try_from(code) {
                Ok(unit) => out.push(unit),
                Err(_) => {
                    let c = char::from_u32(code).unwrap_or('\u{FFFD}');
                    out.extend_from_slice(c.encode_utf16(&mut [0u16; 2]));
                }
            }
            continue;
        }
        let plain = match e {
            "n" => "\n",
            "t" => "\t",
            "r" => "\r",
            "b" => "\u{8}",
            "f" => "\u{c}",
            other => other,
        };
        out.extend(plain.encode_utf16());
    }
    out.extend(s[from..].encode_utf16());
    String::from_utf16_lossy(&out)
}

/// A TOML value this reader keeps.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Text(String),
    Number(i64),
}

/// A whole number as JS reads it (`Number` / `parseInt`): one past what an integer holds is the nearest it holds.
fn integer(digits: &str, radix: u32) -> i64 {
    i64::from_str_radix(digits, radix).unwrap_or_else(|_| {
        if digits.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// A TOML string or integer value on one line; `None` for anything else.
fn value(text: &str) -> Option<Value> {
    let s = js_trim(text);
    if s.starts_with('"') {
        return BASIC_STRING
            .captures(s)
            .map(|m| Value::Text(unescape(&m[1])));
    }
    if s.starts_with('\'') {
        return LITERAL_STRING
            .captures(s)
            .map(|m| Value::Text(m[1].to_string()));
    }
    let n = NUMBER_COMMENT.replace(s, "").replace('_', "");
    if DECIMAL.is_match(&n) {
        return Some(Value::Number(integer(n.trim_start_matches('+'), 10)));
    }
    if HEX.is_match(&n) {
        return Some(Value::Number(integer(&n[2..], 16)));
    }
    None
}

/// A multi-line string (`"""..."""` or `'''...'''`) starting at `lines[i]` after `key =`: its value and the index
/// of its last line; `None` when it is not one or never closes.
fn multiline(first: &str, lines: &[&str], i: usize) -> Option<(String, usize)> {
    let quote = if first.starts_with("\"\"\"") {
        "\"\"\""
    } else if first.starts_with("'''") {
        "'''"
    } else {
        return None;
    };
    // The text after the opening quotes, then whole lines, up to the closing quotes.
    let mut body = first[3..].to_string();
    let mut end = i;
    loop {
        let from = body.rfind('\n').map_or(0, |at| at + 1);
        if let Some(close) = body[from..].find(quote) {
            body.truncate(from + close);
            break;
        }
        end += 1;
        if end >= lines.len() {
            return None;
        }
        let line = lines[end];
        body.push('\n');
        body.push_str(line.strip_suffix('\r').unwrap_or(line));
    }
    // A newline right after the opening quotes is not part of the string.
    if let Some(rest) = body.strip_prefix('\n') {
        body = rest.to_string();
    }
    if quote == "'''" {
        return Some((body, end));
    }
    // A backslash at a line's end joins the next line, without the whitespace that starts it.
    Some((unescape(&LINE_JOIN.replace_all(&body, "")), end))
}

/// The achievements in an achievements.toml; `None` when it has none.
pub fn parse_achievements_toml(text: &str) -> Option<Vec<XdbfAchievement>> {
    fn flush(cur: &mut Option<HashMap<String, Value>>, out: &mut Vec<XdbfAchievement>) {
        let Some(cur) = cur.take() else {
            return;
        };
        let text = |k: &str| match cur.get(k) {
            Some(Value::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let number = |k: &str| match cur.get(k) {
            Some(Value::Number(n)) => *n,
            _ => 0,
        };
        let id = number("id");
        if id > 0 && !out.iter().any(|a| a.id == id) {
            out.push(XdbfAchievement {
                id,
                name: text("label"),
                description: text("description"),
                unachieved: text("unachieved_description"),
                gamerscore: number("gamerscore"),
                flags: number("flags"),
            });
        }
    }

    let mut out: Vec<XdbfAchievement> = Vec::new();
    let mut cur: Option<HashMap<String, Value>> = None;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0usize;
    while i < lines.len() {
        let index = i;
        i += 1;
        // (The trim takes the line's trailing \r with it.)
        let line = js_trim(lines[index]);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if TABLE.is_match(line) {
            flush(&mut cur, &mut out);
            cur = Some(HashMap::new());
            continue;
        }
        if line.starts_with('[') {
            flush(&mut cur, &mut out);
            continue;
        }
        let Some(kv) = KEY_VALUE.captures(line) else {
            continue;
        };
        if let Some((v, end)) = multiline(&kv[2], &lines, index) {
            i = end + 1;
            if let Some(cur) = cur.as_mut() {
                cur.insert(kv[1].to_string(), Value::Text(v));
            }
            continue;
        }
        let Some(cur) = cur.as_mut() else {
            continue;
        };
        if let Some(v) = value(&kv[2]) {
            cur.insert(kv[1].to_string(), v);
        }
    }
    flush(&mut cur, &mut out);
    (!out.is_empty()).then_some(out)
}

/// The game's list with a recompilation's own entries laid over it, as the runtime does: an entry replaces the one
/// with the same id, or is added at the end.
pub fn merge_achievements(
    base: &[XdbfAchievement],
    overlay: &[XdbfAchievement],
) -> Vec<XdbfAchievement> {
    let mut out = base.to_vec();
    for a in overlay {
        match out.iter().position(|b| b.id == a.id) {
            Some(at) => out[at] = a.clone(),
            None => out.push(a.clone()),
        }
    }
    out
}

/// A folder the game's data may be in; `parent` false: its parent is not looked in (it is shared with other games).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataRoot {
    pub dir: PathBuf,
    pub parent: bool,
}

async fn is_file(path: &Path) -> bool {
    fsx::stat(path).await.is_some_and(|info| info.is_file())
}

/// Node's `dirname`: a root is its own parent.
fn dirname(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// The achievements.toml for a game whose data may be in `roots` (in order): <root>\metadata, <root's
/// parent>\metadata (when allowed), then <root>. `None` when there is none.
pub async fn find_achievements_toml(roots: &[MetadataRoot]) -> Option<PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    for root in roots {
        let mut candidates = vec![root.dir.join("metadata").join("achievements.toml")];
        if root.parent {
            candidates.push(
                dirname(&root.dir)
                    .join("metadata")
                    .join("achievements.toml"),
            );
        }
        candidates.push(root.dir.join("achievements.toml"));
        for path in candidates {
            let key = path.to_string_lossy().to_lowercase();
            if !seen.insert(key) {
                continue;
            }
            if is_file(&path).await {
                return Some(path);
            }
        }
    }
    None
}

/// Read and parse an achievements.toml; `None` when it cannot be read, is too big or has no achievements.
pub async fn read_achievements_toml(path: impl AsRef<Path>) -> Option<Vec<XdbfAchievement>> {
    let path = path.as_ref();
    let info = fsx::stat(path).await?;
    if !info.is_file() || info.len() > MAX_TOML {
        return None;
    }
    let text = fsx::read_text(path).await?;
    parse_achievements_toml(&text)
}
