//! The JavaScript semantics the relay's behaviour depends on, written out once.
//!
//! The relay was a Cloudflare Worker in TypeScript; what it accepts, refuses and writes is defined by what
//! JavaScript does with strings (lengths and slices count UTF-16 code units, `trim()` and `\s` have their own
//! idea of white space, `<` compares code units), numbers (`Number()`, `String()`, `Math.round`) and JSON
//! (`JSON.parse` key order, `JSON.stringify` number text). The other modules call these helpers wherever the
//! TypeScript relied on such a rule, so the Rust relay accepts the same requests and writes the same bytes.

use std::cmp::Ordering;

use serde_json::{Map, Number, Value};

// ---------------------------------------------------------------------------------------------------------------
// Strings

/// What `String.prototype.trim` removes and a regular expression's `\s` matches: ECMAScript WhiteSpace and
/// LineTerminator. Not Rust's `char::is_whitespace` (which has U+0085 and lacks U+FEFF).
pub fn is_whitespace(c: char) -> bool {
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
}

/// The inside of a `regex` character class equal to JavaScript's `\s` (use as `[{WS}]` or `[^/{WS}]`).
pub const WS: &str = r"\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

/// `s.trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_whitespace)
}

/// `s.length`: UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, end)`, `end` in UTF-16 code units.
///
/// PORT-NOTE: JavaScript can cut between the two halves of a surrogate pair and keep a lone half; a Rust string
/// cannot hold one, so a character the cut falls inside is left out whole.
pub fn utf16_prefix(s: &str, end: usize) -> &str {
    let mut units = 0;
    for (at, c) in s.char_indices() {
        units += c.len_utf16();
        if units > end {
            return &s[..at];
        }
    }
    s
}

/// `a < b ? -1 : a > b ? 1 : 0` on strings, which is also the order of `Array.prototype.sort()` without a
/// comparer: by UTF-16 code units (not Rust's code-point order, which differs above U+FFFF).
pub fn compare_strings(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

// ---------------------------------------------------------------------------------------------------------------
// Numbers

/// `Number(text)`: the whole trimmed text must be a number ('' is 0, anything else is NaN).
pub fn number_from_str(text: &str) -> f64 {
    let s = trim(text);
    if s.is_empty() {
        return 0.0;
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = s.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |n, c| {
                n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    if is_decimal_literal(s) {
        s.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// StrDecimalLiteral without Infinity: `[+-]? (digits [. digits?] | . digits) ([eE] [+-]? digits)?`.
fn is_decimal_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    let whole = digits(&mut i);
    let mut fraction = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        fraction = digits(&mut i);
    }
    if whole == 0 && fraction == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

/// `Number.isInteger(x)`.
pub fn is_integer(x: f64) -> bool {
    x.is_finite() && x.fract() == 0.0
}

/// `Math.round(x)`: to the nearest whole number, a half going up (towards +Infinity).
pub fn math_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    if x - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `String(x)` for a number: the shortest digits that read back as `x`, in the notation ECMAScript picks
/// (no exponent between 1e-6 and 1e21, no trailing ".0").
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x == 0.0 {
        return "0".to_owned();
    }
    if x < 0.0 {
        return format!("-{}", number_to_string(-x));
    }
    if x.is_infinite() {
        return "Infinity".to_owned();
    }
    // Rust's `{:e}` gives the shortest round-trip digits: "d.ddde<exp>".
    let sci = format!("{x:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap_or(0) + 1;
    if k <= n && n <= 21 {
        return format!("{digits}{}", "0".repeat((n - k) as usize));
    }
    if 0 < n && n <= 21 {
        return format!("{}.{}", &digits[..n as usize], &digits[n as usize..]);
    }
    if -6 < n && n <= 0 {
        return format!("0.{}{digits}", "0".repeat((-n) as usize));
    }
    let e = n - 1;
    let sign = if e < 0 { '-' } else { '+' };
    if k == 1 {
        format!("{digits}e{sign}{}", e.abs())
    } else {
        format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
    }
}

/// A JSON number for `x` as JavaScript would hold it: a whole number is stored as one (so it compares equal to,
/// and prints as, `2` rather than `2.0`). Not finite: null, as `JSON.stringify` writes it.
pub fn json_number(x: f64) -> Value {
    if is_integer(x) && x.abs() <= 9_007_199_254_740_992.0 {
        Value::Number(Number::from(x as i64))
    } else {
        Number::from_f64(x).map_or(Value::Null, Value::Number)
    }
}

/// The value of a JSON number as a JavaScript number.
pub fn number_of(n: &Number) -> f64 {
    n.as_f64().unwrap_or(f64::NAN)
}

/// `String(value)` for a JSON value.
pub fn string_of(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(number_of(n)),
        Value::String(s) => s.clone(),
        Value::Array(items) => join(items, ","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `array.join(separator)`: each element as `String()` makes it, null as ''.
pub fn join(items: &[Value], separator: &str) -> String {
    items
        .iter()
        .map(|item| {
            if item.is_null() {
                String::new()
            } else {
                string_of(item)
            }
        })
        .collect::<Vec<_>>()
        .join(separator)
}

// ---------------------------------------------------------------------------------------------------------------
// JSON

/// `JSON.parse(text)`, or None where it throws. Objects keep their keys in JavaScript's order (see
/// [`normalize`]) and whole numbers are stored as such.
///
/// PORT-NOTE: `serde_json` refuses three inputs `JSON.parse` takes: nesting deeper than 128 levels, a number too
/// large for a double (JavaScript reads Infinity) and an escaped lone surrogate ("\ud800"). The relay refuses
/// such a request ("request is not valid JSON") instead of refusing it a step later.
pub fn json_parse(text: &str) -> Option<Value> {
    let mut value = serde_json::from_str::<Value>(text).ok()?;
    normalize(&mut value);
    Some(value)
}

/// An array index as an object key: "0", "1", ... up to 2^32 - 2, in canonical form.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n < u32::MAX)
}

/// Puts an object's keys in the order JavaScript lists them (`Object.keys`, `JSON.stringify`): array-index keys
/// first, ascending, then the others in the order they were added.
pub fn normalize_key_order(map: &mut Map<String, Value>) {
    if !map.keys().any(|k| array_index(k).is_some()) {
        return;
    }
    let mut indexed: Vec<(u32, String, Value)> = Vec::new();
    let mut named: Vec<(String, Value)> = Vec::new();
    for (key, value) in std::mem::take(map) {
        match array_index(&key) {
            Some(i) => indexed.push((i, key, value)),
            None => named.push((key, value)),
        }
    }
    indexed.sort_by_key(|(i, _, _)| *i);
    for (_, key, value) in indexed {
        map.insert(key, value);
    }
    for (key, value) in named {
        map.insert(key, value);
    }
}

/// A parsed JSON value as JavaScript holds it: keys in JavaScript's order, whole numbers stored as whole numbers.
pub fn normalize(value: &mut Value) {
    match value {
        Value::Number(n) => {
            if n.is_f64() {
                *value = json_number(number_of(n));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        Value::Object(map) => {
            map.values_mut().for_each(normalize);
            normalize_key_order(map);
        }
        _ => {}
    }
}

/// `JSON.stringify(value)`.
pub fn json_stringify(value: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, value, None, 0);
    out
}

/// `JSON.stringify(value, null, 2)`.
pub fn json_stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, value, Some(2), 0);
    out
}

fn write_json_string(out: &mut String, s: &str) {
    // serde_json escapes exactly what JSON.stringify does: '"', '\\' and the control characters below U+0020
    // (\b \f \n \r \t by name, the rest as \u00xx).
    out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()));
}

fn write_json(out: &mut String, value: &Value, indent: Option<usize>, level: usize) {
    let line = |out: &mut String, level: usize| {
        if let Some(width) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(width * level));
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let x = number_of(n);
            out.push_str(&if x.is_finite() {
                number_to_string(x)
            } else {
                "null".to_owned()
            });
        }
        Value::String(s) => write_json_string(out, s),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                line(out, level + 1);
                write_json(out, item, indent, level + 1);
            }
            line(out, level);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                line(out, level + 1);
                write_json_string(out, key);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_json(out, item, indent, level + 1);
            }
            line(out, level);
            out.push('}');
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Bytes, URLs, dates

/// `encodeURIComponent(s)`: every UTF-8 byte but A-Z a-z 0-9 - _ . ! ~ * ' ( ) as %XX.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `atob(text)`: forgiving base64 (padding optional, ASCII white space ignored, trailing bits dropped). None
/// where `atob` throws: a character outside the alphabet, or a length no padding can explain.
pub fn atob(text: &str) -> Option<Vec<u8>> {
    let mut data: Vec<u8> = text
        .bytes()
        .filter(|b| !matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' '))
        .collect();
    if data.len() % 4 == 0 {
        for _ in 0..2 {
            if data.last() == Some(&b'=') {
                data.pop();
            }
        }
    }
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for b in data {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `new TextDecoder().decode(bytes)` (also what `request.text()` and `response.text()` do): UTF-8, a leading
/// byte order mark dropped, invalid sequences replaced by U+FFFD.
pub fn utf8_decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// `new Date(ms).toISOString()`: "2026-11-16T12:30:00.000Z". An error where JavaScript throws a RangeError (a
/// time no Date can hold).
pub fn to_iso_string(ms: i64) -> anyhow::Result<String> {
    use chrono::{Datelike, Timelike};
    let date = chrono::DateTime::from_timestamp_millis(ms)
        .filter(|_| ms.abs() <= 8_640_000_000_000_000)
        .ok_or_else(|| anyhow::anyhow!("Invalid time value"))?;
    let year = date.year();
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    Ok(format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        date.month(),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
        date.timestamp_subsec_millis()
    ))
}

/// `Date.parse(text)` in milliseconds, None for NaN.
pub use crate::js_date::date_parse_ms as date_parse;

#[cfg(test)]
mod js_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_read_and_print_as_javascript_does() {
        assert_eq!(number_from_str(""), 0.0);
        assert_eq!(number_from_str(" 42 "), 42.0);
        assert_eq!(number_from_str("1e3"), 1000.0);
        assert_eq!(number_from_str("0x10"), 16.0);
        assert_eq!(number_from_str(".5"), 0.5);
        assert!(number_from_str("many").is_nan());
        assert!(number_from_str("inf").is_nan());
        assert!(number_from_str("1_000").is_nan());
        assert!(number_from_str("5px").is_nan());
        for (x, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (2.0, "2"),
            (8.5, "8.5"),
            (21.33, "21.33"),
            (-3.0, "-3"),
            (1e21, "1e+21"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (2147483648.0, "2147483648"),
        ] {
            assert_eq!(number_to_string(x), text);
        }
        assert_eq!(number_to_string(f64::NAN), "NaN");
        assert_eq!(math_round(2133.3), 2133.0);
        assert_eq!(math_round(2.5), 3.0);
        assert_eq!(math_round(-2.5), -2.0);
    }

    #[test]
    fn json_keeps_javascript_key_order_and_number_text() {
        let v = json_parse(r#"{"b":1.0,"2":"x","a":[2.50,1e2],"1":null}"#).unwrap();
        assert_eq!(
            json_stringify(&v),
            r#"{"1":null,"2":"x","b":1,"a":[2.5,100]}"#
        );
        assert_eq!(
            json_stringify_pretty(&json!({ "a": [], "b": {}, "c": [1, { "d": "é\n" }] })),
            "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    {\n      \"d\": \"é\\n\"\n    }\n  ]\n}"
        );
        assert!(json_parse("{nope").is_none());
    }

    #[test]
    fn strings_count_utf16_and_trim_as_javascript_does() {
        assert_eq!(utf16_len("a😀"), 3);
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(trim("\u{feff} x\u{85}\n"), "x\u{85}");
        assert_eq!(compare_strings("\u{ffff}", "😀"), Ordering::Greater);
        assert_eq!(encode_uri_component("a b/ç(1)"), "a%20b%2F%C3%A7(1)");
        assert_eq!(atob("aGk"), Some(b"hi".to_vec()));
        assert_eq!(atob("aGk="), Some(b"hi".to_vec()));
        assert_eq!(atob("a"), None);
        assert_eq!(atob("a*b="), None);
        assert_eq!(
            to_iso_string(1_794_832_200_000).unwrap(),
            "2026-11-16T12:30:00.000Z"
        );
        assert_eq!(
            date_parse("2026-11-16T12:30:00.000Z"),
            Some(1_794_832_200_000)
        );
        assert_eq!(date_parse(""), None);
        assert_eq!(
            date_parse("Mon, 16 Nov 2026 12:30:00 GMT"),
            Some(1_794_832_200_000)
        );
    }
}
