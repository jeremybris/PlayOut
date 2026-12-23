//! JavaScript semantics the generators' output depends on: `String(value)`, `JSON.stringify(value, null, n)`,
//! UTF-16 lengths and ordering, `String.prototype.trim`. The generated files must stay byte-identical to what the
//! original Node scripts wrote, so these follow the ECMAScript rules rather than Rust's nearest equivalent.

use std::cmp::Ordering;
use std::io;

use serde_json::ser::{Formatter, PrettyFormatter};
use serde_json::Value;

/// `value === undefined || value === null`.
pub fn is_nullish(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

/// Whether a JSON value is truthy (`None` is `undefined`).
pub fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0 && !x.is_nan()).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `String(value)` for a JSON value (`None` is `undefined`).
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => number_to_js(n),
        Some(Value::String(s)) => s.clone(),
        // Array.prototype.toString: the elements joined with ',', null and undefined as ''.
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// `String(value ?? fallback)`.
pub fn js_string_or(value: Option<&Value>, fallback: &str) -> String {
    if is_nullish(value) {
        fallback.to_string()
    } else {
        js_string(value)
    }
}

/// A JSON number as JavaScript prints it (`13.0` is `13`; an exponent is `1e+21`).
pub fn number_to_js(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    f64_to_js(n.as_f64().unwrap_or(f64::NAN))
}

/// `String(number)` (Number::toString, radix 10).
pub fn f64_to_js(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    // The shortest digits that round-trip (what both JavaScript and Rust's `{:e}` print), laid out by
    // ECMAScript's Number::toString rules.
    let exp_form = format!("{:e}", x.abs());
    let (mantissa, exponent) = exp_form.split_once('e').unwrap_or((exp_form.as_str(), "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exponent.parse::<i32>().unwrap_or(0) + 1;
    let sign = if x < 0.0 { "-" } else { "" };
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let e_sign = if e < 0 { '-' } else { '+' };
        if k == 1 {
            format!("{digits}e{e_sign}{}", e.abs())
        } else {
            format!("{}.{}e{e_sign}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    format!("{sign}{body}")
}

/// `text.length`: the number of UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The order of `a < b` on JavaScript strings, and of `Array.prototype.sort()` without a comparator: by UTF-16
/// code units.
pub fn cmp_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Whether `c` is white space or a line terminator for `String.prototype.trim` and the regex class `\s`.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// `text.trim()`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `text.split(/\s+/).filter(Boolean)`.
pub fn js_split_whitespace(text: &str) -> Vec<&str> {
    text.split(is_js_whitespace)
        .filter(|part| !part.is_empty())
        .collect()
}

/// The members of JavaScript's `\s`, for use inside a character class of the `regex` crate (whose own `\s` lacks
/// U+FEFF).
pub const JS_WHITESPACE_CLASS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// A JavaScript regular expression source (as written for `new RegExp(source, 'u')`) as a [`regex::Regex`].
///
/// Translated: `\uXXXX` and `\u{X}` escapes, `\/`, the ASCII classes `\d` `\w` (and `\D` `\W` outside a character
/// class), JavaScript's `\s` / `\S` (which count U+FEFF as white space) and `.`, which stops at every line
/// terminator. Look-around and back-references have no equivalent in the `regex` crate: such a pattern is an
/// error.
pub fn regex_from_js(source: &str) -> Result<regex::Regex, regex::Error> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len() + 16);
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            i += 2;
            match next {
                'u' => {
                    if chars.get(i) == Some(&'{') {
                        let end = chars[i..].iter().position(|c| *c == '}').map(|at| i + at);
                        if let Some(end) = end {
                            let hex: String = chars[i + 1..end].iter().collect();
                            out.push_str(&format!("\\x{{{hex}}}"));
                            i = end + 1;
                            continue;
                        }
                    }
                    let hex: String = chars[i..chars.len().min(i + 4)].iter().collect();
                    if hex.len() == 4 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
                        out.push_str(&format!("\\x{{{hex}}}"));
                        i += 4;
                    } else {
                        out.push_str("\\u");
                    }
                }
                '/' => out.push('/'),
                'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                'w' => out.push_str(if in_class {
                    "A-Za-z0-9_"
                } else {
                    "[A-Za-z0-9_]"
                }),
                's' => {
                    if in_class {
                        out.push_str(JS_WHITESPACE_CLASS);
                    } else {
                        out.push_str(&format!("[{JS_WHITESPACE_CLASS}]"));
                    }
                }
                'D' if !in_class => out.push_str("[^0-9]"),
                'W' if !in_class => out.push_str("[^A-Za-z0-9_]"),
                'S' if !in_class => out.push_str(&format!("[^{JS_WHITESPACE_CLASS}]")),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        match c {
            '[' if !in_class => {
                in_class = true;
                out.push('[');
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            // Inside a class the `regex` crate reads these as set operators or a nested class.
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '.' if !in_class => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
            other => out.push(other),
        }
        i += 1;
    }
    regex::Regex::new(&out)
}

/// serde_json's pretty printer with JavaScript's number text.
struct JsFormatter<'a> {
    pretty: PrettyFormatter<'a>,
}

impl Formatter for JsFormatter<'_> {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(f64_to_js(value).as_bytes())
    }
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.begin_array(writer)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.end_array(writer)
    }
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.pretty.begin_array_value(writer, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.end_array_value(writer)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.begin_object(writer)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.end_object(writer)
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.pretty.begin_object_key(writer, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.begin_object_value(writer)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.pretty.end_object_value(writer)
    }
}

/// serde_json's compact printer with JavaScript's number text.
struct JsCompactFormatter;

impl Formatter for JsCompactFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(f64_to_js(value).as_bytes())
    }
}

/// `JSON.stringify(value, null, indent)`: `indent` spaces a level, or everything on one line when it is 0.
///
/// serde_json already writes strings the way JSON.stringify does (the same short escapes, `\u00xx` in lower case
/// for the other control characters, everything else as it is) and keeps the keys in insertion order
/// (`preserve_order`); only numbers needed JavaScript's rules.
pub fn stringify(value: &Value, indent: usize) -> String {
    use serde::Serialize;
    let mut out = Vec::new();
    let result = if indent == 0 {
        let mut ser = serde_json::Serializer::with_formatter(&mut out, JsCompactFormatter);
        value.serialize(&mut ser)
    } else {
        let spaces = " ".repeat(indent);
        let formatter = JsFormatter {
            pretty: PrettyFormatter::with_indent(spaces.as_bytes()),
        };
        let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
        value.serialize(&mut ser)
    };
    // Writing a `Value` into a `Vec` cannot fail.
    if result.is_err() {
        return String::new();
    }
    String::from_utf8(out).unwrap_or_default()
}

/// `text.replace(/\r\n/g, '\n')`.
pub fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_print_as_in_javascript() {
        assert_eq!(f64_to_js(13.0), "13");
        assert_eq!(f64_to_js(8.5), "8.5");
        assert_eq!(f64_to_js(-0.25), "-0.25");
        assert_eq!(f64_to_js(1e21), "1e+21");
        assert_eq!(f64_to_js(1.5e-7), "1.5e-7");
        assert_eq!(f64_to_js(0.000001), "0.000001");
        assert_eq!(f64_to_js(123456789012345680000.0), "123456789012345680000");
    }

    #[test]
    fn stringify_matches_json_stringify() {
        let value = json!({ "a": [], "b": {}, "c": [1, 2.0, "x\u{1}\n"], "d": null });
        assert_eq!(
            stringify(&value, 2),
            "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    2,\n    \"x\\u0001\\n\"\n  ],\n  \"d\": null\n}"
        );
        assert_eq!(
            stringify(&value, 0),
            r#"{"a":[],"b":{},"c":[1,2,"x\u0001\n"],"d":null}"#
        );
        assert_eq!(
            stringify(&json!({ "a": [1] }), 1),
            "{\n \"a\": [\n  1\n ]\n}"
        );
    }

    #[test]
    fn strings_follow_utf16() {
        assert_eq!(utf16_len("a\u{1F600}"), 3);
        // U+FF5E sorts after U+1F600 in UTF-16 code units (0xFF5E > 0xD83D), before it in code points.
        assert_eq!(cmp_utf16("\u{FF5E}", "\u{1F600}"), Ordering::Greater);
        assert_eq!(js_trim("\u{FEFF} a\u{A0}"), "a");
        assert_eq!(js_string(Some(&json!([1, null, "a"]))), "1,,a");
    }

    #[test]
    fn javascript_patterns_are_translated() {
        let control = regex_from_js(r"^[^\u0000-\u001f\u007f]*\S[^\u0000-\u001f\u007f]*$").unwrap();
        assert!(control.is_match("Zelda"));
        assert!(!control.is_match("Zel\tda"));
        assert!(!control.is_match("\u{FEFF}"));
        assert!(!control.is_match(""));
        let digits = regex_from_js(r"^\d{2}[\d-]\w$").unwrap();
        assert!(digits.is_match("12-a"));
        assert!(!digits.is_match("١٢-a"));
        assert!(regex_from_js(r"^a.b$").unwrap().is_match("a b"));
        assert!(!regex_from_js(r"^a.b$").unwrap().is_match("a\rb"));
        assert!(regex_from_js(r"^https:\/\/x$")
            .unwrap()
            .is_match("https://x"));
        assert!(regex_from_js(r"(?<=a)b").is_err());
    }
}
