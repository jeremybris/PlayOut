//! Minimal edits of an RTSS profile (an ini file: `[Section]` lines and `Key=Value` lines). The power helper's C#
//! (helper/csharp.rs, class PlayOutPower.RtssIni) does the same edits as SYSTEM; helper_csharp_tests.rs compiles it and
//! compares the two on the same cases, so keep them in step.
//!
//! Every line PlayOut does not change is kept as it is, in its order, with the file's own line ending (CRLF for a
//! new file, as RTSS writes them).

use crate::util::text::js_trim;

struct SplitLines {
    lines: Vec<String>,
    nl: &'static str,
    trailing: bool,
}

fn split_lines(text: &str) -> SplitLines {
    let nl = if text.contains("\r\n") {
        "\r\n"
    } else if text.contains('\n') {
        "\n"
    } else {
        "\r\n"
    };
    let trailing = text.is_empty() || text.ends_with('\n');
    let mut lines: Vec<String> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n')
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };
    if !lines.is_empty() && text.ends_with('\n') {
        lines.pop();
    }
    SplitLines {
        lines,
        nl,
        trailing,
    }
}

fn is_header(line: &str) -> bool {
    let t = js_trim(line);
    // At least 2 long: '[' alone starts and ends with a bracket too.
    t.len() >= 2 && t.starts_with('[') && t.ends_with(']')
}

fn is_section(line: &str, section: &str) -> bool {
    if !is_header(line) {
        return false;
    }
    let t = js_trim(line);
    js_trim(&t[1..t.len() - 1]).to_lowercase() == section.to_lowercase()
}

/// The key of a `Key=Value` line (trimmed), or None for headers, comments and other lines.
fn key_of(line: &str) -> Option<&str> {
    let t = js_trim(line);
    if t.is_empty() || t.starts_with(';') || t.starts_with('#') || t.starts_with('[') {
        return None;
    }
    match t.find('=') {
        Some(eq) if eq > 0 => Some(js_trim(&t[..eq])),
        _ => None,
    }
}

fn is_key(line: &str, key: &str) -> bool {
    key_of(line).is_some_and(|k| k.to_lowercase() == key.to_lowercase())
}

fn section_range(lines: &[String], section: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|l| is_section(l, section))?;
    let mut end = start + 1;
    while end < lines.len() && !is_header(&lines[end]) {
        end += 1;
    }
    Some((start, end))
}

/// A key's value in a section (text after '=', trimmed), or None when absent. The first one wins.
pub fn get_ini_value(text: Option<&str>, section: &str, key: &str) -> Option<String> {
    let text = text.filter(|t| !t.is_empty())?;
    let SplitLines { lines, .. } = split_lines(text);
    let (start, end) = section_range(&lines, section)?;
    for line in &lines[start + 1..end] {
        if is_key(line, key) {
            // A key line always has its '='.
            let eq = line.find('=')?;
            return Some(js_trim(&line[eq + 1..]).to_string());
        }
    }
    None
}

/// Set `key=value` in `[section]` (None removes every `key=` line of that section). A missing key goes after the
/// section's last non-blank line; a missing section is added at the end. Returns `text` itself when nothing changes.
pub fn set_ini_value(text: Option<&str>, section: &str, key: &str, value: Option<&str>) -> String {
    let source = text.unwrap_or("");
    let SplitLines {
        mut lines,
        nl,
        trailing,
    } = split_lines(source);
    let changed;
    match section_range(&lines, section) {
        None => {
            let Some(value) = value else {
                return source.to_string();
            };
            lines.push(format!("[{section}]"));
            lines.push(format!("{key}={value}"));
            changed = true;
        }
        Some((start, end)) => {
            let found: Vec<usize> = (start + 1..end)
                .filter(|&i| is_key(&lines[i], key))
                .collect();
            match value {
                None => {
                    for &i in found.iter().rev() {
                        lines.remove(i);
                    }
                    changed = !found.is_empty();
                }
                Some(value) => {
                    if let Some(&i) = found.first() {
                        let next = format!("{}={value}", key_of(&lines[i]).unwrap_or_default());
                        if lines[i] != next {
                            lines[i] = next;
                            changed = true;
                        } else {
                            changed = false;
                        }
                    } else {
                        let mut at = end;
                        while at - 1 > start && js_trim(&lines[at - 1]).is_empty() {
                            at -= 1;
                        }
                        lines.insert(at, format!("{key}={value}"));
                        changed = true;
                    }
                }
            }
        }
    }
    if !changed {
        return source.to_string();
    }
    let mut out = lines.join(nl);
    if trailing {
        out.push_str(nl);
    }
    out
}

/// Nothing but section headers and blank lines: a file PlayOut created that holds no setting any more.
pub fn ini_is_empty(text: Option<&str>) -> bool {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return true;
    };
    split_lines(text)
        .lines
        .iter()
        .all(|l| js_trim(l).is_empty() || is_header(l))
}
