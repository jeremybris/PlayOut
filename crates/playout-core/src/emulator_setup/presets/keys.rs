//! Small read-only helpers the presets use to decide whether a key is still missing (or still the emulator's own
//! default) before writing it. Writing goes through `ini.rs`.

use std::path::Path;

/// The lines of a text file (BOM and line endings removed), or `None` when the file does not exist.
pub async fn read_lines(file: &Path) -> anyhow::Result<Option<Vec<String>>> {
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(err) if crate::util::fs::is_missing(&err) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    // Node's 'utf8' decoding: invalid sequences become U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(Some(split_lines(text)))
}

/// `text.split(/\r?\n/)`.
pub(crate) fn split_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

/// The value of `key` in INI section body lines (`key=value` or `key = value`, key compared case-insensitively,
/// `;`/`#` comment lines skipped, a trailing `;comment` kept as part of the value), or `None` when it is absent.
pub fn ini_value(lines: Option<&[String]>, key: &str) -> Option<String> {
    let lines = lines?;
    let wanted = key.to_lowercase();
    for line in lines {
        let t = line.trim_start();
        if t.starts_with(';') || t.starts_with('#') {
            continue;
        }
        let Some(eq) = t.find('=') else { continue };
        if t[..eq].trim().to_lowercase() == wanted {
            return Some(t[eq + 1..].trim().to_string());
        }
    }
    None
}

/// JavaScript's `Number(text)` for the config values the presets read: surrounding whitespace ignored, an empty
/// string is 0, decimal / exponent / `0x` `0o` `0b` forms, `Infinity`, and NaN for everything else.
///
/// PORT-NOTE: not an export of keys.ts; the presets called `Number()` directly, and this keeps its leniency in
/// one place.
pub(crate) fn js_number(text: &str) -> f64 {
    let t = text.trim();
    if t.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return f64::NAN;
        }
        digits.chars().fold(0.0, |acc, c| {
            acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
        })
    };
    if let Some(rest) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return radix(rest, 16);
    }
    if let Some(rest) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return radix(rest, 8);
    }
    if let Some(rest) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return radix(rest, 2);
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's parser also takes "inf", "nan" and "infinity", which JavaScript does not.
    if !t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
        || !t.chars().any(|c| c.is_ascii_digit())
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}
