//! Valve's text KeyValues format (port of `src/main/util/vdf.ts`).
//!
//! The TypeScript parsed with the npm package `@node-steam/vdf` (2.2.0); [`parse`] is that parser written by hand,
//! with the same output shape: every value is text unless it reads as a number (then it is a number), or is the
//! word `true` / `false` / `null`; escapes inside quotes are kept as written (`\\` stays two characters).

use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::fs::read_text_if_exists;
use super::text::js_trim;

/// A VDF value: text, a number, or a nested object. `Bool` and `Null` are what the parser makes of the bare words
/// `true`, `false` and `null` (the TypeScript type left them out, the parser did not).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VdfValue {
    Bool(bool),
    Number(f64),
    String(String),
    Object(VdfObject),
    Null,
}

/// A VDF object, keys in JavaScript's order: whole-number keys first (ascending), then the rest as written.
pub type VdfObject = IndexMap<String, VdfValue>;

impl VdfValue {
    pub fn as_object(&self) -> Option<&VdfObject> {
        match self {
            VdfValue::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            VdfValue::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            VdfValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, VdfValue::Object(_))
    }
}

impl From<VdfObject> for VdfValue {
    fn from(object: VdfObject) -> Self {
        VdfValue::Object(object)
    }
}

impl From<&str> for VdfValue {
    fn from(text: &str) -> Self {
        VdfValue::String(text.to_string())
    }
}

impl From<String> for VdfValue {
    fn from(text: String) -> Self {
        VdfValue::String(text)
    }
}

impl From<f64> for VdfValue {
    fn from(n: f64) -> Self {
        VdfValue::Number(n)
    }
}

/// The text is not VDF (JS: `SyntaxError`, or the `TypeError` the npm parser ran into).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct VdfError(pub String);

/// True when a double-quoted string is still open at the end of the text. @node-steam/vdf 2.2.0 looped forever on
/// such input (it kept appending lines past the end of the array), so `parse_vdf` rejects it up front.
pub fn has_unterminated_string(text: &str) -> bool {
    let mut open = false;
    let mut in_block_comment = false;
    for raw_line in text.split('\n') {
        let line = js_trim(raw_line);
        if !open {
            if in_block_comment {
                if line.contains("*/") {
                    in_block_comment = false;
                }
                continue;
            }
            if line.starts_with("//") {
                continue;
            }
            if line.starts_with("/*") {
                if !line.contains("*/") {
                    in_block_comment = true;
                }
                continue;
            }
        }
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' && open {
                chars.next();
                continue;
            }
            if ch == '"' {
                open = !open;
            }
        }
    }
    open
}

/// One `"key" "value"` (or `"key"` alone) at the start of a line, as the npm parser's regular expression read it.
/// Groups: 2 quoted key, 3 bare key, 6 quoted value, 7 its closing quote, 8 bare value. JS `.` matches no line
/// terminator, which is spelled out here.
static PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"^("((?:\\[^\n\r\x{2028}\x{2029}]|[^\\"])+)"|([a-z0-9\-_]+))"#,
        r#"([ \t]*("((?:\\[^\n\r\x{2028}\x{2029}]|[^\\"])*)(")?|([a-z0-9\-_]+)))?"#
    ))
    .expect("static regex")
});

static DECIMAL_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("static regex")
});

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

/// JS `String(number)`.
fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    let abs = n.abs();
    if abs >= 1e21 || abs < 1e-6 {
        // JS writes "1e+21" / "1.5e-7"; Rust writes "1e21" / "1.5e-7".
        let s = format!("{n:e}");
        return match s.split_once('e') {
            Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
            _ => s,
        };
    }
    // Rust's Display is the shortest round-trip form too, without an exponent and without ".0".
    format!("{n}")
}

/// What the npm parser's stack held: an object (by its path from the root), or a value that is no object (a key
/// that already held text was opened as a section: anything put in it is a TypeError).
enum Frame {
    Object(Vec<String>),
    Primitive,
}

fn object_at<'a>(root: &'a mut VdfObject, path: &[String]) -> Option<&'a mut VdfObject> {
    let mut current = root;
    for key in path {
        current = match current.get_mut(key) {
            Some(VdfValue::Object(object)) => object,
            _ => return None,
        };
    }
    Some(current)
}

/// A key JavaScript lists first, in numeric order: a canonical whole number below 2^32 - 1.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty()
        || (key.len() > 1 && key.starts_with('0'))
        || !key.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

/// Puts an object's keys (and its nested objects') in JavaScript's property order.
fn js_key_order(object: &mut VdfObject) {
    if object.keys().any(|key| array_index(key).is_some()) {
        // Stable: the keys that are no whole numbers stay as written, after the numbers.
        object.sort_by(|a, _, b, _| match (array_index(a), array_index(b)) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    for value in object.values_mut() {
        if let VdfValue::Object(nested) = value {
            js_key_order(nested);
        }
    }
}

fn invalid_syntax(line: usize) -> VdfError {
    VdfError(format!("VDF | Parse: Invalid syntax on line {}", line + 1))
}

fn not_an_object() -> VdfError {
    VdfError("VDF | Parse: a value was put in something that is not a section".to_string())
}

/// `@node-steam/vdf`'s `parse` (2.2.0), line by line as it read them.
pub fn parse(text: &str) -> Result<VdfObject, VdfError> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut root = VdfObject::new();
    let mut stack: Vec<Frame> = vec![Frame::Object(Vec::new())];
    let mut expect = false;
    let mut comment = false;
    let mut i = 0usize;
    while i < lines.len() {
        let mut line = js_trim(lines[i]).to_string();
        let first = line.chars().next();
        if line.starts_with("/*") && line.ends_with("*/") {
            i += 1;
            continue;
        }
        if line.starts_with("/*") {
            comment = true;
            i += 1;
            continue;
        }
        if line.ends_with("*/") {
            comment = false;
            i += 1;
            continue;
        }
        if comment || line.is_empty() || first == Some('/') {
            i += 1;
            continue;
        }
        if first == Some('{') {
            expect = false;
            i += 1;
            continue;
        }
        if expect {
            return Err(invalid_syntax(i));
        }
        if first == Some('}') {
            stack.pop();
            i += 1;
            continue;
        }
        loop {
            let m = PAIR.captures(&line).ok_or_else(|| invalid_syntax(i))?;
            let key = m
                .get(2)
                .or(m.get(3))
                .map(|k| k.as_str().to_string())
                .unwrap_or_default();
            let val = m.get(6).or(m.get(8)).map(|v| v.as_str().to_string());
            let Some(val) = val else {
                // A section: `"key"` alone, its `{` on a following line.
                let mut path = match stack.last() {
                    Some(Frame::Object(path)) => path.clone(),
                    _ => return Err(not_an_object()),
                };
                let object = object_at(&mut root, &path).ok_or_else(not_an_object)?;
                let is_section = match object.get(&key) {
                    None => {
                        object.insert(key.clone(), VdfValue::Object(VdfObject::new()));
                        true
                    }
                    Some(value) => value.is_object(),
                };
                // A key that already holds text: entered all the same, and a failure once something is put in it.
                let frame = if is_section {
                    path.push(key);
                    Frame::Object(path)
                } else {
                    Frame::Primitive
                };
                stack.push(frame);
                expect = true;
                break;
            };
            if m.get(7).is_none() && m.get(8).is_none() {
                // The quoted value goes on over the next line.
                i += 1;
                // PORT-NOTE: past the last line the npm parser appended 'undefined' for ever (parse_vdf rejects
                // such text before it gets here); this parser fails instead.
                let next = lines
                    .get(i)
                    .ok_or_else(|| VdfError("VDF: unterminated quoted string".to_string()))?;
                line.push('\n');
                line.push_str(next);
                continue;
            }
            let object = match stack.last() {
                Some(Frame::Object(path)) => {
                    object_at(&mut root, path).ok_or_else(not_an_object)?
                }
                _ => return Err(not_an_object()),
            };
            let number = js_number(&val);
            let value = if !val.is_empty() && !number.is_nan() {
                Some(VdfValue::Number(number))
            } else {
                match val.as_str() {
                    "true" => Some(VdfValue::Bool(true)),
                    "false" => Some(VdfValue::Bool(false)),
                    "null" => Some(VdfValue::Null),
                    // The key is set to `undefined`: there, but with nothing to read.
                    "undefined" => None,
                    _ => Some(VdfValue::String(val)),
                }
            };
            match value {
                Some(value) => {
                    object.insert(key, value);
                }
                None => {
                    object.shift_remove(&key);
                }
            }
            break;
        }
        i += 1;
    }
    if stack.len() != 1 {
        return Err(VdfError(
            "VDF | Parse: Open parentheses somewhere".to_string(),
        ));
    }
    js_key_order(&mut root);
    Ok(root)
}

/// Parse Valve's text KeyValues format (libraryfolders.vdf, appmanifest_*.acf, localconfig.vdf).
pub fn parse_vdf(text: &str) -> anyhow::Result<VdfObject> {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if has_unterminated_string(body) {
        return Err(VdfError("VDF: unterminated quoted string".to_string()).into());
    }
    Ok(parse(body)?)
}

pub async fn read_vdf_file(path: impl AsRef<Path>) -> Option<VdfObject> {
    let text = read_text_if_exists(path).await?;
    parse_vdf(&text).ok()
}

/// Where a lookup starts: an object, or a value that may be one.
#[derive(Debug, Clone, Copy)]
pub enum VdfNode<'a> {
    Object(&'a VdfObject),
    Value(&'a VdfValue),
}

/// What [`vdf_get`] can look into: `&VdfObject`, `&VdfValue`, and an `Option` of either (the result of another
/// lookup).
pub trait VdfRef<'a> {
    fn vdf_node(self) -> Option<VdfNode<'a>>;
}

impl<'a> VdfRef<'a> for &'a VdfObject {
    fn vdf_node(self) -> Option<VdfNode<'a>> {
        Some(VdfNode::Object(self))
    }
}

impl<'a> VdfRef<'a> for &'a VdfValue {
    fn vdf_node(self) -> Option<VdfNode<'a>> {
        Some(VdfNode::Value(self))
    }
}

impl<'a, T: VdfRef<'a>> VdfRef<'a> for Option<T> {
    fn vdf_node(self) -> Option<VdfNode<'a>> {
        self.and_then(VdfRef::vdf_node)
    }
}

/// Case-insensitive nested lookup: `vdf_get(&obj, &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"])`.
///
/// With no keys the answer is the value itself; a `&VdfObject` is no `VdfValue`, so that one case gives `None`.
pub fn vdf_get<'a>(obj: impl VdfRef<'a>, keys: &[&str]) -> Option<&'a VdfValue> {
    let mut current = obj.vdf_node()?;
    for key in keys {
        let object = match current {
            VdfNode::Object(object) => object,
            VdfNode::Value(VdfValue::Object(object)) => object,
            VdfNode::Value(_) => return None,
        };
        let lower = key.to_lowercase();
        let found = object.iter().find(|(k, _)| k.to_lowercase() == lower)?;
        current = VdfNode::Value(found.1);
    }
    match current {
        VdfNode::Value(value) => Some(value),
        VdfNode::Object(_) => None,
    }
}

/// The value as text (`String(value)`), `None` for an object, the bare word `null` (`typeof null` is 'object') or
/// nothing.
pub fn vdf_string<'a>(value: impl Into<Option<&'a VdfValue>>) -> Option<String> {
    match value.into()? {
        VdfValue::Object(_) | VdfValue::Null => None,
        VdfValue::String(text) => Some(text.clone()),
        VdfValue::Number(n) => Some(js_number_to_string(*n)),
        VdfValue::Bool(b) => Some(b.to_string()),
    }
}

/// The value as a finite number (`Number(value)`), `None` for an object, `null`, nothing, or text that is
/// no number.
pub fn vdf_number<'a>(value: impl Into<Option<&'a VdfValue>>) -> Option<f64> {
    let n = match value.into()? {
        VdfValue::Object(_) | VdfValue::Null => return None,
        VdfValue::String(text) => js_number(text),
        VdfValue::Number(n) => *n,
        VdfValue::Bool(b) => f64::from(u8::from(*b)),
    };
    n.is_finite().then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "\u{FEFF}\"AppState\"\r\n{\r\n\t\"appid\"\t\t\"220\"\r\n\t\"name\"\t\t\"Half-Life 2\"\r\n\t\"installdir\"\t\t\"Half-Life 2\"\r\n\t// a comment\r\n\t\"UserConfig\"\r\n\t{\r\n\t\t\"language\"\t\t\"english\"\r\n\t\t\"path\"\t\t\"C:\\\\Games\\\\\\\"HL2\\\"\"\r\n\t}\r\n}\r\n";

    #[test]
    fn parses_a_manifest_into_text_numbers_and_sections() {
        let parsed = parse_vdf(MANIFEST).unwrap();
        assert_eq!(
            vdf_get(&parsed, &["appstate", "APPID"]),
            Some(&VdfValue::Number(220.0))
        );
        assert_eq!(
            vdf_string(vdf_get(&parsed, &["AppState", "appid"])).as_deref(),
            Some("220")
        );
        assert_eq!(
            vdf_number(vdf_get(&parsed, &["AppState", "appid"])),
            Some(220.0)
        );
        assert_eq!(
            vdf_string(vdf_get(&parsed, &["AppState", "name"])).as_deref(),
            Some("Half-Life 2")
        );
        // Escapes stay as written.
        assert_eq!(
            vdf_string(vdf_get(&parsed, &["AppState", "UserConfig", "path"])).as_deref(),
            Some("C:\\\\Games\\\\\\\"HL2\\\"")
        );
        let section = vdf_get(&parsed, &["AppState", "UserConfig"]);
        assert!(section.is_some_and(VdfValue::is_object));
        assert_eq!(vdf_string(section), None);
        assert_eq!(
            vdf_string(vdf_get(section, &["Language"])).as_deref(),
            Some("english")
        );
        assert_eq!(vdf_get(&parsed, &["AppState", "missing", "x"]), None);
        assert_eq!(vdf_number(vdf_get(&parsed, &["AppState", "name"])), None);
    }

    #[test]
    fn orders_whole_number_keys_first_like_javascript() {
        let parsed = parse_vdf(
            "\"libraryfolders\"\n{\n\t\"contentstatsid\"\t\"5\"\n\t\"10\"\n\t{\n\t}\n\t\"2\"\n\t{\n\t}\n}\n",
        )
        .unwrap();
        let folders = vdf_get(&parsed, &["libraryfolders"])
            .and_then(VdfValue::as_object)
            .unwrap();
        assert_eq!(
            folders.keys().collect::<Vec<_>>(),
            ["2", "10", "contentstatsid"]
        );
    }

    #[test]
    fn rejects_an_open_string_an_open_section_and_stray_text() {
        assert!(has_unterminated_string("\"a\" \"b"));
        assert!(!has_unterminated_string(
            "\"a\" \"b\\\"c\"\n// \"open\n/* \"open\n*/"
        ));
        assert!(parse_vdf("\"a\" \"b").is_err());
        assert!(parse_vdf("\"a\"\n{\n\"b\" \"c\"\n").is_err());
        assert!(parse_vdf("\"a\"\n\"b\" \"c\"\n").is_err());
        assert!(parse_vdf("???").is_err());
        assert_eq!(parse_vdf("").unwrap(), VdfObject::new());
    }

    #[test]
    fn reads_a_value_that_spans_lines_and_the_bare_words() {
        let parsed = parse_vdf("\"a\" \"one\ntwo\"\nb true\nc null\nd text\n").unwrap();
        assert_eq!(vdf_string(parsed.get("a")).as_deref(), Some("one\ntwo"));
        assert_eq!(parsed.get("b"), Some(&VdfValue::Bool(true)));
        assert_eq!(parsed.get("c"), Some(&VdfValue::Null));
        // `typeof null` is 'object': neither text nor a number.
        assert_eq!(vdf_string(parsed.get("c")), None);
        assert_eq!(vdf_number(parsed.get("c")), None);
        assert_eq!(vdf_string(parsed.get("b")).as_deref(), Some("true"));
        assert_eq!(parsed.get("d"), Some(&VdfValue::String("text".into())));
    }
}
