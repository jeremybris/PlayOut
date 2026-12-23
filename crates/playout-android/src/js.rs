//! JavaScript and Node behaviour the Android backend's TypeScript relied on, reproduced where the result depends on it
//! (helpers of the port: no TypeScript counterpart). The paths are Android's, so `path` is Node's posix flavour
//! (`android/web/shims/path.ts` was exactly that).

use chrono::{DateTime, SecondsFormat, Utc};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// `Date.now()`.
pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date().toISOString()`: UTC with milliseconds and a `Z`.
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date(ms).toISOString()`.
pub fn iso_of_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `Date.parse(iso)`; `None` is JavaScript's `NaN`.
pub use playout_shared::js_date::date_parse_ms;

/// What `encodeURIComponent` leaves alone besides letters and digits: `- _ . ! ~ * ' ( )`.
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

/// `encodeURIComponent(text)`.
pub fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

/// `Number(text)`: surrounding white space ignored, an empty string is 0, `0x` / `0o` / `0b` integers, `Infinity`,
/// decimal numbers with an exponent; anything else is `NaN`.
pub fn js_number(text: &str) -> f64 {
    let t = text.trim();
    if t.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() {
            return f64::NAN;
        }
        let mut value = 0f64;
        for c in digits.chars() {
            match c.to_digit(radix) {
                Some(d) => value = value * radix as f64 + d as f64,
                None => return f64::NAN,
            }
        }
        value
    };
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return radix(hex, 16);
    }
    if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return radix(oct, 8);
    }
    if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return radix(bin, 2);
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's parser also takes "inf", "nan" and "infinity", which JavaScript does not: digits, one dot, an exponent.
    let decimal = t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E'));
    if !decimal || !t.chars().any(|c| c.is_ascii_digit()) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// A JavaScript number as JSON writes it: `3`, not `3.0`, for a whole number.
pub fn json_number(value: f64) -> serde_json::Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serde_json::Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    }
}

/// JavaScript truthiness of an optional string: present and not empty.
pub fn truthy(text: Option<&str>) -> bool {
    text.is_some_and(|t| !t.is_empty())
}

// --- path (posix) -----------------------------------------------------------------------------------------------

/// `path.dirname(p)`.
pub fn dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let bytes = path.as_bytes();
    let has_root = bytes[0] == b'/';
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    for i in (1..bytes.len()).rev() {
        if bytes[i] == b'/' {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None => (if has_root { "/" } else { "." }).to_string(),
        Some(1) if has_root => "//".to_string(),
        Some(end) => path[..end].to_string(),
    }
}

/// `path.basename(p)`: the last part, trailing slashes ignored.
pub fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// `path.basename(p, ext)`: the last part without `ext` when it ends with it (and is more than it).
pub fn basename_without(path: &str, ext: &str) -> String {
    let base = basename(path);
    if !ext.is_empty() && base != ext && base.ends_with(ext) {
        base[..base.len() - ext.len()].to_string()
    } else {
        base
    }
}

/// `path.extname(p)`: from the last dot of the last part; none for a leading dot ("..", ".bashrc") or no dot.
pub fn extname(path: &str) -> String {
    let base = basename(path);
    match base.rfind('.') {
        None | Some(0) => String::new(),
        Some(i) => {
            // ".." has its last dot right after a leading dot: no extension.
            if base[..i].chars().all(|c| c == '.') {
                String::new()
            } else {
                base[i..].to_string()
            }
        }
    }
}

/// `path.join(a, b)` for the simple "folder + name" joins of the backend.
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_follow_node_posix() {
        assert_eq!(
            dirname("/storage/emulated/0/ROMs/snes/Game.sfc"),
            "/storage/emulated/0/ROMs/snes"
        );
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("a"), ".");
        assert_eq!(dirname(""), ".");
        assert_eq!(dirname("/a/b/"), "/a");
        assert_eq!(basename("/a/b/Game (USA).sfc"), "Game (USA).sfc");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(extname("/a/Game (USA).sfc"), ".sfc");
        assert_eq!(extname("/a/.hidden"), "");
        assert_eq!(extname("/a/noext"), "");
        assert_eq!(extname("/a/v1.2/file"), "");
        assert_eq!(basename_without("/a/Game.tar.gz", ".gz"), "Game.tar");
        assert_eq!(basename_without("/a/Game.sfc", ""), "Game.sfc");
        assert_eq!(join("/a", "b.json"), "/a/b.json");
    }

    #[test]
    fn number_follows_javascript() {
        assert_eq!(js_number(" 42 "), 42.0);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("12px").is_nan());
        assert!(js_number("inf").is_nan());
        assert!(js_number("nan").is_nan());
        assert_eq!(json_number(3.0), serde_json::json!(3));
        assert_eq!(json_number(2.5), serde_json::json!(2.5));
    }

    #[test]
    fn uri_component_keeps_the_marks_javascript_keeps() {
        assert_eq!(
            encode_uri_component("Game (USA) & more!.png"),
            "Game%20(USA)%20%26%20more!.png"
        );
        assert_eq!(encode_uri_component("Pokémon"), "Pok%C3%A9mon");
    }

    #[test]
    fn iso_timestamps_round_trip() {
        assert_eq!(iso_of_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(date_parse_ms("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(date_parse_ms("nope"), None);
    }
}
