// Game-name normalization shared by the recompilation catalog (grouping several recompilations of one game) and
// the library matcher (a ROM / store game to its recompilations). Deliberately strict: only spelling noise is
// removed (case, punctuation, accents, ™®©, "&", a leading or trailing "The", No-Intro / Redump tags in brackets),
// never words, so two different games never collapse into one. A bracketed year or demo note is part of the name:
// "Prey (2006)" is not Prey (2017), "Sonic the Hedgehog (2013)" not the Genesis game, an E3 demo not the retail game.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use unicode_normalization::UnicodeNormalization;

// JavaScript's `\s` is Unicode White_Space plus U+FEFF, without U+0085 (NEL): `[\s\u{FEFF}--\u{85}]`.
/// Bracketed parts: "(USA)", "(Rev 1)", "[!]", "(Disc 1)", "(2006)".
static BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\u{FEFF}--\u{85}]*[(\[{][^)\]}]*[)\]}]").expect("BRACKETS is a valid regex")
});

/// Bracketed text that tells one game from another and is kept: a release year, a demo.
// ASCII-only classes, word boundary and case folding, as in JavaScript without the `u` flag.
static KEPT_BRACKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^(?:19|20)\d\d$|\bdemo\b").expect("KEPT_BRACKET is a valid regex")
});

/// "Legend of Zelda, The - Majora's Mask" / "Legend of Zelda, The": the article moved to the end of the first part.
// The JavaScript look-ahead `(?=\s*(?:[-:–—]|$))` is a captured group put back by the replacement.
static TRAILING_THE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r",[\s\u{FEFF}--\u{85}]*the([\s\u{FEFF}--\u{85}]*(?:[-:–—]|$))")
        .expect("TRAILING_THE is a valid regex")
});

static LEADING_THE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^the[\s\u{FEFF}--\u{85}]+").expect("LEADING_THE is a valid regex")
});

static NOT_ALNUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("NOT_ALNUM is a valid regex"));

static WHITESPACE_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\u{FEFF}--\u{85}]+").expect("WHITESPACE_RUN is a valid regex")
});

static TRAILING_BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[\s\u{FEFF}--\u{85}]*[(\[{][^)\]}]*[)\]}])+[\s\u{FEFF}--\u{85}]*$")
        .expect("TRAILING_BRACKETS is a valid regex")
});

// JavaScript's `.` leaves out \n, \r, U+2028 and U+2029; "version" folds case over ASCII only.
static VERSION_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([^\n\r\u{2028}\u{2029}]*[^\s\u{FEFF}--\u{85}])[\s\u{FEFF}--\u{85}]+(?i-u:version)$",
    )
    .expect("VERSION_WORD is a valid regex")
});

/// JavaScript's `String.prototype.trim` (White_Space and U+FEFF, without U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

fn bracket_text(part: &str) -> String {
    // `part` is optional whitespace, then one opening and one closing bracket (both ASCII) around the text.
    let trimmed = js_trim(part);
    let inner = js_trim(
        trimmed
            .get(1..trimmed.len().saturating_sub(1))
            .unwrap_or(""),
    );
    if KEPT_BRACKET.is_match(inner) {
        format!(" {inner} ")
    } else {
        " ".to_string()
    }
}

/// The comparable form of a game name: lowercase ASCII letters and digits only. "Legend of Zelda, The - Majora's
/// Mask (USA)" and "The Legend of Zelda: Majora's Mask" both give "legendofzeldamajorasmask"; "Prey (2006)" gives
/// "prey2006".
pub fn normalize_game_title(title: &str) -> String {
    // Before NFKD, which would spell "™" out as "TM".
    let folded: String = title
        .chars()
        .filter(|c| !matches!(c, '™' | '®' | '©'))
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .collect();
    let t = BRACKETS.replace_all(&folded, |caps: &Captures<'_>| bracket_text(&caps[0]));
    let t = t.replace('&', " and ").to_lowercase();
    let t = js_trim(&t);
    let t = TRAILING_THE.replace(t, "${1}");
    let t = LEADING_THE.replace(&t, "");
    NOT_ALNUM.replace_all(&t, "").into_owned()
}

/// The name without any bracketed part (TOSEC's "Doom (1993)(id Software)" -> "Doom"), or None when it has none.
pub fn without_brackets(title: &str) -> Option<String> {
    let t = BRACKETS.replace_all(title, " ");
    let t = WHITESPACE_RUN.replace_all(&t, " ");
    let t = js_trim(&t);
    if !t.is_empty() && t != js_trim(title) {
        Some(t.to_string())
    } else {
        None
    }
}

/// The name without a trailing "Version" (No-Intro's "Pokemon - Emerald Version (USA, Europe)" -> "Pokemon - Emerald",
/// the catalogs' "Pokémon Platinum Version" -> "Pokémon Platinum"), or None when it has none. Bracketed tags after it
/// go too.
pub fn without_version_word(title: &str) -> Option<String> {
    let base = TRAILING_BRACKETS.replace(title, "");
    let caps = VERSION_WORD.captures(js_trim(&base))?;
    let name = caps.get(1)?.as_str();
    if normalize_game_title(name).is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// The key one game's recompilations are grouped under: "<systemId>:<normalized name>".
pub fn title_key_of(system_id: &str, game: &str) -> String {
    format!("{system_id}:{}", normalize_game_title(game))
}
