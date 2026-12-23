// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
//
//! The helper's output lines, written the way the original writes them: `JsonObject.ToJsonString` with
//! `JavaScriptEncoder.UnsafeRelaxedJsonEscaping` (.NET's System.Text.Json), so a line is byte for byte what the C#
//! helper prints: members in the order they were added, no spaces, and the same characters escaped the same way.

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::dotnet::{Error, PResult};

/// A member's value: the kinds of `JsonValue` the helper writes.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    String(String),
    Bool(bool),
    /// An `int`, `uint` or `long`.
    Integer(i128),
    /// A `double`.
    Double(f64),
}

impl From<&str> for JsonValue {
    fn from(value: &str) -> Self {
        JsonValue::String(value.to_string())
    }
}

impl From<String> for JsonValue {
    fn from(value: String) -> Self {
        JsonValue::String(value)
    }
}

impl From<bool> for JsonValue {
    fn from(value: bool) -> Self {
        JsonValue::Bool(value)
    }
}

impl From<i32> for JsonValue {
    fn from(value: i32) -> Self {
        JsonValue::Integer(i128::from(value))
    }
}

impl From<u32> for JsonValue {
    fn from(value: u32) -> Self {
        JsonValue::Integer(i128::from(value))
    }
}

impl From<i64> for JsonValue {
    fn from(value: i64) -> Self {
        JsonValue::Integer(i128::from(value))
    }
}

impl From<f64> for JsonValue {
    fn from(value: f64) -> Self {
        JsonValue::Double(value)
    }
}

/// One JSON object on one line (without the line end).
pub fn to_json_string(members: &[(&str, JsonValue)]) -> PResult<String> {
    let mut line = String::from("{");
    for (index, (name, value)) in members.iter().enumerate() {
        if index > 0 {
            line.push(',');
        }
        write_string(&mut line, name);
        line.push(':');
        match value {
            JsonValue::String(text) => write_string(&mut line, text),
            JsonValue::Bool(true) => line.push_str("true"),
            JsonValue::Bool(false) => line.push_str("false"),
            JsonValue::Integer(number) => line.push_str(&number.to_string()),
            JsonValue::Double(number) => line.push_str(&format_double(*number)?),
        }
    }
    line.push('}');
    Ok(line)
}

fn write_string(line: &mut String, text: &str) {
    line.push('"');
    for character in text.chars() {
        match character {
            '"' => line.push_str("\\\""),
            '\\' => line.push_str("\\\\"),
            '\u{0008}' => line.push_str("\\b"),
            '\t' => line.push_str("\\t"),
            '\n' => line.push_str("\\n"),
            '\u{000C}' => line.push_str("\\f"),
            '\r' => line.push_str("\\r"),
            other if must_escape(other) => {
                let mut units = [0u16; 2];
                for unit in other.encode_utf16(&mut units) {
                    line.push_str(&format!("\\u{unit:04X}"));
                }
            }
            other => line.push(other),
        }
    }
    line.push('"');
}

/// What the relaxed encoder still escapes: everything outside the Basic Multilingual Plane, and the BMP characters
/// that are not "defined" for it: controls, format characters, separators other than the space, private-use and
/// unassigned code points.
///
/// PORT-NOTE: .NET decides "defined" from the Unicode tables built into its runtime, this port from the
/// `unicode-properties` crate's. A character assigned in a Unicode version only one of the two knows is written
/// literally by one and as `\uXXXX` by the other; both are the same JSON string to whoever parses the line.
fn must_escape(character: char) -> bool {
    if character == ' ' {
        return false;
    }
    if u32::from(character) > 0xFFFF {
        return true;
    }
    matches!(
        character.general_category(),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::Surrogate
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::SpaceSeparator
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
    )
}

/// A `double` as `Utf8JsonWriter` writes it: the shortest digits that read back as the same number, without an
/// exponent while the number's decimal exponent is in -4..15 (`12`, `1.1`, `0.0001`), else as `1E+15`, `1E-05`.
fn format_double(value: f64) -> PResult<String> {
    if !value.is_finite() {
        return Err(Error::argument_plain(
            ".NET number values such as positive and negative infinity cannot be written as valid JSON. To make it \
             work when using 'JsonSerializer', consider specifying \
             'JsonNumberHandling.AllowNamedFloatingPointLiterals' (see \
             https://learn.microsoft.com/dotnet/api/system.text.json.serialization.jsonnumberhandling).",
        ));
    }
    if value == 0.0 {
        return Ok(if value.is_sign_negative() { "-0".to_string() } else { "0".to_string() });
    }

    // Rust's `{:e}` gives the shortest round-trip digits: "-1.2345e-7".
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();

    let mut text = String::new();
    if value < 0.0 {
        text.push('-');
    }
    if !(-4..15).contains(&exponent) {
        text.push_str(&digits[..1]);
        if digits.len() > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        text.push('E');
        text.push(if exponent < 0 { '-' } else { '+' });
        text.push_str(&format!("{:02}", exponent.abs()));
    } else if exponent < 0 {
        text.push_str("0.");
        text.push_str(&"0".repeat((-exponent - 1) as usize));
        text.push_str(&digits);
    } else {
        let whole = exponent as usize + 1;
        if digits.len() <= whole {
            text.push_str(&digits);
            text.push_str(&"0".repeat(whole - digits.len()));
        } else {
            text.push_str(&digits[..whole]);
            text.push('.');
            text.push_str(&digits[whole..]);
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(members: &[(&str, JsonValue)]) -> String {
        to_json_string(members).unwrap()
    }

    #[test]
    fn members_keep_their_order_and_have_no_spaces() {
        assert_eq!(
            line(&[
                ("type", "done".into()),
                ("kind", "fpkg".into()),
                ("unpackable", true.into()),
                ("contentId", "UP0000-PPSA12345_00-TESTPACKAGE00000".into()),
                ("contentType", 32u32.into()),
                ("size", 1_975_830i64.into()),
            ]),
            r#"{"type":"done","kind":"fpkg","unpackable":true,"contentId":"UP0000-PPSA12345_00-TESTPACKAGE00000","contentType":32,"size":1975830}"#
        );
        assert_eq!(line(&[]), "{}");
        assert_eq!(line(&[("unpackable", false.into())]), r#"{"unpackable":false}"#);
    }

    #[test]
    fn strings_are_escaped_like_the_relaxed_encoder() {
        let escaped = |text: &str| line(&[("m", text.into())]);
        assert_eq!(escaped(r"C:\Games\out"), r#"{"m":"C:\\Games\\out"}"#);
        assert_eq!(escaped("say \"hi\""), r#"{"m":"say \"hi\""}"#);
        assert_eq!(escaped("a\u{8}\t\n\u{c}\rb"), r#"{"m":"a\b\t\n\f\rb"}"#);
        assert_eq!(escaped("\u{0}\u{1f}\u{7f}"), r#"{"m":"\u0000\u001F\u007F"}"#);
        // The relaxed encoder leaves HTML-sensitive characters and non-ASCII letters alone.
        assert_eq!(escaped("<a href='x'>&+/é日本"), r#"{"m":"<a href='x'>&+/é日本"}"#);
        // Separators other than the space, format characters, private use and unassigned code points are escaped.
        assert_eq!(escaped("a b\u{a0}c"), r#"{"m":"a b\u00A0c"}"#);
        assert_eq!(escaped("\u{2028}\u{2029}\u{3000}"), r#"{"m":"\u2028\u2029\u3000"}"#);
        assert_eq!(escaped("\u{feff}\u{200b}\u{ad}"), r#"{"m":"\uFEFF\u200B\u00AD"}"#);
        assert_eq!(escaped("\u{e000}\u{ffff}\u{378}"), r#"{"m":"\uE000\uFFFF\u0378"}"#);
        // Outside the BMP: always as a surrogate pair.
        assert_eq!(escaped("\u{1F600}"), r#"{"m":"\uD83D\uDE00"}"#);
        assert_eq!(escaped("\u{20000}"), r#"{"m":"\uD840\uDC00"}"#);
    }

    #[test]
    fn doubles_print_like_dotnet() {
        let double = |value: f64| format_double(value).unwrap();
        assert_eq!(double(0.0), "0");
        assert_eq!(double(-0.0), "-0");
        assert_eq!(double(12.0), "12");
        assert_eq!(double(100.0), "100");
        assert_eq!(double(1.1), "1.1");
        assert_eq!(double(0.1), "0.1");
        assert_eq!(double(-2.5), "-2.5");
        assert_eq!(double(1234.5678), "1234.5678");
        assert_eq!(double(0.0001), "0.0001");
        assert_eq!(double(0.00001), "1E-05");
        assert_eq!(double(0.0000015), "1.5E-06");
        assert_eq!(double(123456789012345.0), "123456789012345");
        assert_eq!(double(1e15), "1E+15");
        assert_eq!(double(1.2345678901234568e17), "1.2345678901234568E+17");
        assert_eq!(double(1e300), "1E+300");
        assert_eq!(double(-1.5e-7), "-1.5E-07");
        assert!(format_double(f64::NAN).is_err());
        assert!(format_double(f64::INFINITY).is_err());
    }

    #[test]
    fn numbers_cover_the_whole_range_of_their_types() {
        assert_eq!(line(&[("n", i64::MIN.into())]), r#"{"n":-9223372036854775808}"#);
        assert_eq!(line(&[("n", u32::MAX.into())]), r#"{"n":4294967295}"#);
        assert_eq!(line(&[("n", (-1i32).into())]), r#"{"n":-1}"#);
        assert_eq!(line(&[("n", 1.5f64.into())]), r#"{"n":1.5}"#);
    }
}
