//! Title and text helpers (port of `src/main/util/text.ts`).

use std::sync::LazyLock;

use playout_shared::convert::without_xiso_suffix;
use regex::{Captures, Regex};

/// JS white space (`\s`, and what `trim` strips): WhiteSpace + LineTerminator.
pub(crate) fn is_js_whitespace(c: char) -> bool {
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

/// JS `String.prototype.trim` (Rust's `trim` plus the BOM, which JS counts as white space).
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// The JS `\s` class, for the `regex` crate (whose `\s` leaves the BOM out and takes U+0085 in): the characters of
/// [`is_js_whitespace`].
macro_rules! js_s {
    () => {
        r"[\x09-\x0D\x20\x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]"
    };
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

static LEADING_ARTICLE: LazyLock<Regex> =
    LazyLock::new(|| re(concat!(r"^(?i:the|a|an)", js_s!(), "+")));
// White space other than JS's own (U+0085) is replaced by a space like punctuation.
static NOT_LETTER_DIGIT_SPACE: LazyLock<Regex> =
    LazyLock::new(|| re(concat!(r"[^\p{L}\p{N}", js_s!(), "]")));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(concat!(js_s!(), "+")));
static EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.[^./\\]+$"));
static TAG: LazyLock<Regex> = LazyLock::new(|| re(concat!(js_s!(), r"*[(\[]([^()\[\]]*)[)\]]")));
static TRAILING_DASH: LazyLock<Regex> = LazyLock::new(|| re(concat!(js_s!(), r"+[-–—]+$")));
static TRAILING_ARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^([^\n\r\x{2028}\x{2029}]*),",
        js_s!(),
        r"*(?i:(The|A|An))$"
    ))
});
static TRADEMARKS: LazyLock<Regex> = LazyLock::new(|| re(r"[™®©]"));
static ICON_INDEX: LazyLock<Regex> = LazyLock::new(|| re(r",-?[0-9]+$"));

/// Lower-case sort key without a leading article or punctuation.
pub fn sort_title(title: &str) -> String {
    let lower = title.to_lowercase();
    let no_article = LEADING_ARTICLE.replace(&lower, "");
    let no_punctuation = NOT_LETTER_DIGIT_SPACE.replace_all(&no_article, " ");
    let collapsed = SPACES.replace_all(&no_punctuation, " ");
    js_trim(&collapsed).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedTitle {
    pub title: String,
    /// Region/version tags found in parentheses or brackets, e.g. ['USA', 'Rev 1'].
    pub tags: Vec<String>,
}

/// Turn a ROM file name such as "Super Mario World (USA) [!].sfc" into { title: 'Super Mario World', tags: ['USA',
/// '!'] }. The extension is removed when `strip_extension` is true (default: `None`), with a trimmed Xbox image's
/// ".xiso" in front of it ("Halo (USA).xiso.iso" is "Halo").
pub fn clean_rom_title(file_name: &str, strip_extension: impl Into<Option<bool>>) -> CleanedTitle {
    let mut name = file_name.to_string();
    if strip_extension.into().unwrap_or(true) {
        name = without_xiso_suffix(&EXTENSION.replace(&name, ""));
    }
    let mut tags: Vec<String> = Vec::new();
    name = TAG
        .replace_all(&name, |caps: &Captures<'_>| {
            let t = js_trim(&caps[1]);
            if !t.is_empty() {
                tags.push(t.to_string());
            }
            ""
        })
        .into_owned();
    name = name.replace('_', " ");
    name = js_trim(&SPACES.replace_all(&name, " ")).to_string();
    // "DRIVECLUB - [EU] [EN]" leaves "DRIVECLUB -" once its tags are gone.
    name = TRAILING_DASH.replace(&name, "").into_owned();
    // "Legend of Zelda, The" -> "The Legend of Zelda"
    if let Some(m) = TRAILING_ARTICLE.captures(&name) {
        name = format!("{} {}", &m[2], &m[1]);
    }
    CleanedTitle {
        title: if name.is_empty() {
            file_name.to_string()
        } else {
            name
        },
        tags,
    }
}

/// JS `Number.prototype.toFixed(1)`: the nearest tenth of the number's exact value, a tie going up (Rust's `{:.1}`
/// sends a tie to the even digit: 1.25 would read "1.2", JS says "1.3").
fn to_fixed_1(value: f64) -> String {
    // The exact decimal expansion of a double has at most 1074 fractional digits.
    let exact = format!("{:.1074}", value.abs());
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, "0"));
    let digits = fraction.as_bytes();
    let mut tenths: u128 = whole.parse::<u128>().unwrap_or(0) * 10
        + u128::from(digits.first().map_or(0, |d| d - b'0'));
    if digits.get(1).is_some_and(|d| *d >= b'5') {
        tenths += 1;
    }
    let sign = if value < 0.0 && tenths != 0 { "-" } else { "" };
    format!("{sign}{}.{}", tenths / 10, tenths % 10)
}

pub fn format_hours(minutes: f64) -> String {
    if minutes.is_nan() || minutes < 1.0 {
        return "0 hours".to_string();
    }
    let hours = minutes / 60.0;
    if hours < 1.0 {
        // Math.round: a half goes up.
        return format!("{} min", (minutes + 0.5).floor());
    }
    let fixed = to_fixed_1(hours);
    format!("{} hours", fixed.strip_suffix(".0").unwrap_or(&fixed))
}

/// Playnite's RemoveTrademarks: drop ™ ® © and collapse whitespace.
pub fn remove_trademarks(name: &str) -> String {
    let stripped = TRADEMARKS.replace_all(name, "");
    js_trim(&SPACES.replace_all(&stripped, " ")).to_string()
}

/// The file part of an Uninstall DisplayIcon value: `"C:\x\game.ico",0` -> `C:\x\game.ico`.
pub fn display_icon_path(value: &str) -> String {
    let no_index = ICON_INDEX.replace(js_trim(value), "");
    js_trim(no_index.trim_matches('"')).to_string()
}
