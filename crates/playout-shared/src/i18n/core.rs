//! PlayOut's translation core (docs/TRANSLATING.md, src/shared/i18n/EXTRACTION.md). Pure functions over catalogs, so
//! the backend, the UI and the tests share one implementation; `i18n/mod.rs` binds them to the language files in
//! locales/.
//!
//! A catalog is every string of one language, flattened to "<namespace>.<path>" keys: locales/es/settingsSystem.json's
//! { "language": { "label": "Idioma" } } is the key "settingsSystem.language.label". English is the source language
//! and the fallback for anything a translation leaves out.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::collation::locale_compare_en;

/// English: the source of every string, and the fallback for a key a language does not have.
pub const SOURCE_LANGUAGE: &str = "en";

/// locales/<code>/_language.json: what the Language setting shows for a language.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LanguageInfo {
    /// The folder name: a BCP 47 code such as "es" or "pt-BR".
    pub code: String,
    /// The language's name in English ("Spanish").
    pub name: String,
    /// The language's name in itself ("Español"): what the Language setting lists.
    pub native_name: String,
    /// Made by a translation tool, not checked by a speaker yet: the Language setting says so.
    pub machine_translated: bool,
    /// Free text for translators (who made it, what is left).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// One language: its description and its strings by full key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    pub info: LanguageInfo,
    pub messages: IndexMap<String, String>,
}

/// One value of [`TranslateVars`]: TS `string | number`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum TranslateVar {
    Number(f64),
    Text(String),
}

impl fmt::Display for TranslateVar {
    /// What JS `String(value)` gives.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TranslateVar::Text(s) => f.write_str(s),
            TranslateVar::Number(n) => f.write_str(&js_number_to_string(*n)),
        }
    }
}

impl From<&str> for TranslateVar {
    fn from(v: &str) -> Self {
        TranslateVar::Text(v.to_string())
    }
}
impl From<String> for TranslateVar {
    fn from(v: String) -> Self {
        TranslateVar::Text(v)
    }
}
impl From<&String> for TranslateVar {
    fn from(v: &String) -> Self {
        TranslateVar::Text(v.clone())
    }
}
impl From<std::borrow::Cow<'_, str>> for TranslateVar {
    fn from(v: std::borrow::Cow<'_, str>) -> Self {
        TranslateVar::Text(v.into_owned())
    }
}
macro_rules! translate_var_from_number {
    ($($ty:ty),*) => {
        $(
            impl From<$ty> for TranslateVar {
                fn from(v: $ty) -> Self {
                    TranslateVar::Number(v as f64)
                }
            }
            impl From<&$ty> for TranslateVar {
                fn from(v: &$ty) -> Self {
                    TranslateVar::Number(*v as f64)
                }
            }
        )*
    };
}
translate_var_from_number!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, f32, f64);

/// The values for a string's {name} placeholders, by name.
pub type TranslateVars = IndexMap<String, TranslateVar>;

/// Build a [`TranslateVars`]: `translate_vars! { "name" => title, "count" => 3 }` (the TS `{ name: title, count: 3 }`).
#[macro_export]
macro_rules! translate_vars {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut vars = $crate::i18n::core::TranslateVars::new();
        $(
            vars.insert(
                ::std::string::ToString::to_string(&$key),
                $crate::i18n::core::TranslateVar::from($value),
            );
        )*
        vars
    }};
}

/// Look a key up in the current language. `vars` fills {name} placeholders; a numeric `count` also picks the plural
/// form (key_one, key_other, ...: see plural_keys).
pub type Translate = Arc<dyn Fn(&str, Option<&TranslateVars>) -> String + Send + Sync>;

/// The language metadata file in every language folder: not a namespace.
pub const LANGUAGE_FILE: &str = "_language";

/// A namespace (file) name: letters, digits, '-' and '_', starting with a letter.
static NAMESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_-]*$").expect("static regex"));

static LOCALE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\\/])locales[\\/]([^\\/]+)[\\/]([^\\/]+)\.json$").expect("static regex")
});

/// `{name}`: JS `\w` is ASCII only.
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([A-Za-z0-9_]+)\}").expect("static regex"));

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
        let s = format!("{:e}", n);
        return match s.split_once('e') {
            Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
            _ => s,
        };
    }
    // Rust's Display is the shortest round-trip form too, without an exponent and without ".0".
    format!("{}", n)
}

/// JS `String.prototype.trim`: Rust's `trim`, plus the BOM and without U+0085, which JS does not count as white space.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

fn flatten_into(value: &Value, prefix: &str, out: &mut IndexMap<String, String>) {
    match value {
        Value::String(s) => {
            if !prefix.is_empty() {
                out.insert(prefix.to_string(), s.clone());
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                if prefix.is_empty() {
                    flatten_into(child, key, out);
                } else {
                    flatten_into(child, &format!("{prefix}.{key}"), out);
                }
            }
        }
        // Anything else (numbers, arrays, null) is not a string a translator wrote: ignored.
        _ => {}
    }
}

/// Nested JSON objects of strings flattened to dotted paths ({ a: { b: 'x' } } -> 'a.b' = 'x').
pub fn flatten_messages(
    value: &Value,
    prefix: &str,
    out: Option<IndexMap<String, String>>,
) -> IndexMap<String, String> {
    let mut out = out.unwrap_or_default();
    flatten_into(value, prefix, &mut out);
    out
}

/// What [`parse_locale_path`] reads from a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalePath {
    pub lang: String,
    pub namespace: String,
}

/// "./locales/es/settingsSystem.json" (any prefix) -> { lang: 'es', namespace: 'settingsSystem' }.
pub fn parse_locale_path(path: &str) -> Option<LocalePath> {
    let m = LOCALE_PATH.captures(path)?;
    Some(LocalePath {
        lang: m.get(1)?.as_str().to_string(),
        namespace: m.get(2)?.as_str().to_string(),
    })
}

fn language_info(code: &str, raw: &Value) -> LanguageInfo {
    let text = |field: &str| -> Option<String> {
        match raw.get(field) {
            Some(Value::String(s)) => {
                let trimmed = js_trim(s);
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            _ => None,
        }
    };
    let name = text("name").unwrap_or_else(|| code.to_string());
    LanguageInfo {
        // The folder decides the code, so a copied _language.json with the old code cannot hide a language.
        code: code.to_string(),
        native_name: text("nativeName").unwrap_or_else(|| name.clone()),
        name,
        machine_translated: raw.get("machineTranslated") == Some(&Value::Bool(true)),
        notes: text("notes"),
    }
}

/// Catalogs from the language files (path -> parsed JSON, as the TS `import.meta.glob` handed them over). A folder
/// counts as a language once it has _language.json; namespace files without it are ignored.
pub fn build_catalogs(files: &IndexMap<String, Value>) -> IndexMap<String, Catalog> {
    let mut infos: IndexMap<String, &Value> = IndexMap::new();
    let mut namespaces: IndexMap<String, Vec<(String, &Value)>> = IndexMap::new();
    for (path, data) in files {
        let Some(parsed) = parse_locale_path(path) else {
            continue;
        };
        if parsed.namespace == LANGUAGE_FILE {
            infos.insert(parsed.lang, data);
            continue;
        }
        if !NAMESPACE.is_match(&parsed.namespace) {
            continue;
        }
        namespaces
            .entry(parsed.lang)
            .or_default()
            .push((parsed.namespace, data));
    }
    let mut catalogs = IndexMap::new();
    for (code, raw) in infos {
        let mut messages = IndexMap::new();
        if let Some(list) = namespaces.get(&code) {
            for (namespace, data) in list {
                flatten_into(data, namespace, &mut messages);
            }
        }
        let info = language_info(&code, raw);
        catalogs.insert(code, Catalog { info, messages });
    }
    catalogs
}

/// Every language, English first, then by English name.
pub fn list_languages(catalogs: &IndexMap<String, Catalog>) -> Vec<LanguageInfo> {
    let mut list: Vec<LanguageInfo> = catalogs.values().map(|c| c.info.clone()).collect();
    list.sort_by(|a, b| {
        match (a.code == SOURCE_LANGUAGE, b.code == SOURCE_LANGUAGE) {
            // Codes are unique map keys, so both at once cannot happen; Equal keeps the order total.
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => locale_compare_en(&a.name, &b.name),
        }
    });
    list
}

fn base_of(code: &str) -> String {
    code.to_lowercase()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_string()
}

/// The available language that best serves `wanted` (a BCP 47 code, any case, '_' or '-'), or None:
/// the same code ("pt-BR" -> "pt-BR"), then the bare language ("es-MX" -> "es"), then another region of it
/// ("pt" -> "pt-BR").
pub fn match_language<S: AsRef<str>>(wanted: &str, available: &[S]) -> Option<String> {
    let norm = js_trim(wanted).replace('_', "-").to_lowercase();
    if norm.is_empty() {
        return None;
    }
    let find = |pred: &dyn Fn(&str) -> bool| -> Option<String> {
        available
            .iter()
            .map(AsRef::as_ref)
            .find(|code| pred(code))
            .map(str::to_string)
    };
    if let Some(exact) = find(&|code| code.to_lowercase() == norm) {
        return Some(exact);
    }
    let base = base_of(&norm);
    find(&|code| code.to_lowercase() == base).or_else(|| find(&|code| base_of(code) == base))
}

/// Steam's language names (HKCU\Software\Valve\Steam\Language, Steam > Settings > Interface) as BCP 47 codes. Steam
/// names a few by region ("latam" is Latin American Spanish, "brazilian" Brazilian Portuguese, "koreana" Korean).
pub static STEAM_LANGUAGES: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("arabic", "ar"),
        ("brazilian", "pt-BR"),
        ("bulgarian", "bg"),
        ("czech", "cs"),
        ("danish", "da"),
        ("dutch", "nl"),
        ("english", "en"),
        ("finnish", "fi"),
        ("french", "fr"),
        ("german", "de"),
        ("greek", "el"),
        ("hungarian", "hu"),
        ("indonesian", "id"),
        ("italian", "it"),
        ("japanese", "ja"),
        ("korean", "ko"),
        ("koreana", "ko"),
        ("latam", "es-419"),
        ("norwegian", "nb"),
        ("polish", "pl"),
        ("portuguese", "pt"),
        ("romanian", "ro"),
        ("russian", "ru"),
        ("schinese", "zh-CN"),
        ("spanish", "es"),
        ("swedish", "sv"),
        ("tchinese", "zh-TW"),
        ("thai", "th"),
        ("turkish", "tr"),
        ("ukrainian", "uk"),
        ("vietnamese", "vi"),
    ])
});

/// Steam's language name as a code, or None when it is empty or unknown.
pub fn steam_language_code(steam_name: Option<&str>) -> Option<String> {
    let steam_name = steam_name?;
    if steam_name.is_empty() {
        return None;
    }
    STEAM_LANGUAGES
        .get(js_trim(steam_name).to_lowercase().as_str())
        .map(|code| code.to_string())
}

/// Where the first-start language came from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LanguageSource {
    #[serde(rename = "steam")]
    Steam,
    #[serde(rename = "windows")]
    Windows,
    #[serde(rename = "default")]
    Default,
}

impl LanguageSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            LanguageSource::Steam => "steam",
            LanguageSource::Windows => "windows",
            LanguageSource::Default => "default",
        }
    }
}

impl fmt::Display for LanguageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LanguageSource {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "steam" => Ok(LanguageSource::Steam),
            "windows" => Ok(LanguageSource::Windows),
            "default" => Ok(LanguageSource::Default),
            other => Err(anyhow::anyhow!("unknown language source: {other}")),
        }
    }
}

/// One source's wanted languages, for [`pick_language`]. `source` is never `Default` here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageCandidate {
    pub source: LanguageSource,
    pub codes: Vec<String>,
}

/// What [`pick_language`] chose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedLanguage {
    pub code: String,
    pub source: LanguageSource,
}

/// The first-start language: the first candidate PlayOut has a translation for, in the order given (Steam's, then
/// Windows' preferred languages), else English. `source` says which one won, for the log.
pub fn pick_language<S: AsRef<str>>(
    candidates: &[LanguageCandidate],
    available: &[S],
) -> PickedLanguage {
    for candidate in candidates {
        for wanted in &candidate.codes {
            if let Some(code) = match_language(wanted, available) {
                return PickedLanguage {
                    code,
                    source: candidate.source,
                };
            }
        }
    }
    PickedLanguage {
        code: SOURCE_LANGUAGE.to_string(),
        source: LanguageSource::Default,
    }
}

/// A CLDR plural category (what `Intl.PluralRules.select` returns).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluralCategory {
    Zero,
    One,
    Two,
    Few,
    Many,
    Other,
}

impl PluralCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            PluralCategory::Zero => "zero",
            PluralCategory::One => "one",
            PluralCategory::Two => "two",
            PluralCategory::Few => "few",
            PluralCategory::Many => "many",
            PluralCategory::Other => "other",
        }
    }
}

/// CLDR's plural operands of a number written the way `Intl.PluralRules` writes it by default (at most three
/// fraction digits, no trailing zeros).
struct Operands {
    /// The integer digits.
    i: u64,
    /// How many fraction digits are written.
    v: u32,
    /// The fraction digits as an integer (no trailing zeros, so CLDR's `t` is the same number).
    f: u64,
}

impl Operands {
    fn of(count: f64) -> Option<Operands> {
        if !count.is_finite() {
            return None;
        }
        // ICU rounds the shortest decimal form, halves up ("1.0005" -> 1.001). `{:.3}` would round the binary value,
        // which can lie just below the half.
        let written = format!("{}", count.abs());
        let (int_part, frac_part) = written.split_once('.').unwrap_or((written.as_str(), ""));
        let (int_part, frac_part) = match (frac_part.get(..3), frac_part.as_bytes().get(3)) {
            (Some(kept), Some(next)) => {
                // Fraction digits past the third only exist below 2^53, so the whole number fits.
                let kept = kept.parse::<u64>().ok()? + u64::from(*next >= b'5');
                let int = int_part.parse::<u64>().ok()? + kept / 1000;
                (int.to_string(), format!("{:03}", kept % 1000))
            }
            _ => (int_part.to_string(), frac_part.to_string()),
        };
        let frac_part = frac_part.trim_end_matches('0');
        // A number too long for u64 keeps its last digits: the rules only look at remainders and at 0 / 1 / 2.
        let int_tail = if int_part.len() > 18 {
            &int_part[int_part.len() - 18..]
        } else {
            int_part.as_str()
        };
        let mut i = int_tail.parse::<u64>().ok()?;
        if int_part.len() > 18 && i < 1_000_000 {
            i += 1_000_000_000_000_000_000;
        }
        Some(Operands {
            i,
            v: frac_part.len() as u32,
            f: if frac_part.is_empty() {
                0
            } else {
                frac_part.parse::<u64>().ok()?
            },
        })
    }

    /// CLDR's `n` when it is a whole number: every rule that compares `n` only holds for whole numbers.
    fn n(&self) -> Option<u64> {
        (self.v == 0).then_some(self.i)
    }
}

fn within(value: u64, low: u64, high: u64) -> bool {
    (low..=high).contains(&value)
}

/// The CLDR cardinal plural rules (plurals.xml, CLDR 48) of `lang`, a lower-case primary language subtag;
/// `european_portuguese` tells pt-PT from pt.
fn plural_rule(lang: &str, european_portuguese: bool, o: &Operands) -> PluralCategory {
    use PluralCategory::*;
    let (i, v, f) = (o.i, o.v, o.f);
    let n = o.n();
    let n_is = |x: u64| n == Some(x);
    let n_in = |low: u64, high: u64| n.is_some_and(|n| within(n, low, high));
    let n_mod_in = |m: u64, low: u64, high: u64| n.is_some_and(|n| within(n % m, low, high));
    // "A million of": compact-number exponents never occur here (e = 0).
    let millions = i != 0 && i % 1_000_000 == 0 && v == 0;
    match lang {
        // No plural forms.
        "bm" | "bo" | "dz" | "hnj" | "id" | "ig" | "ii" | "in" | "ja" | "jbo" | "jv" | "jw"
        | "kde" | "kea" | "km" | "ko" | "lkt" | "lo" | "ms" | "my" | "nqo" | "osa" | "sah"
        | "ses" | "sg" | "su" | "th" | "to" | "tpi" | "vi" | "wo" | "yo" | "yue" | "zh" => Other,

        "am" | "as" | "bn" | "doi" | "fa" | "gu" | "hi" | "kn" | "kok" | "pcm" | "zu" => {
            if i == 0 || n_is(1) {
                One
            } else {
                Other
            }
        }
        "ff" | "hy" | "kab" => {
            if i == 0 || i == 1 {
                One
            } else {
                Other
            }
        }
        "fr" => {
            if i == 0 || i == 1 {
                One
            } else if millions {
                Many
            } else {
                Other
            }
        }
        "pt" if european_portuguese => {
            if i == 1 && v == 0 {
                One
            } else if millions {
                Many
            } else {
                Other
            }
        }
        "pt" => {
            if i == 0 || i == 1 {
                One
            } else if millions {
                Many
            } else {
                Other
            }
        }
        "ast" | "de" | "en" | "et" | "fi" | "fy" | "gl" | "ia" | "io" | "ji" | "lij" | "nl"
        | "sc" | "sv" | "sw" | "ur" | "yi" => {
            if i == 1 && v == 0 {
                One
            } else {
                Other
            }
        }
        "ca" | "it" | "lld" | "scn" | "vec" => {
            if i == 1 && v == 0 {
                One
            } else if millions {
                Many
            } else {
                Other
            }
        }
        "es" => {
            if n_is(1) {
                One
            } else if millions {
                Many
            } else {
                Other
            }
        }
        "si" => {
            if n_is(0) || n_is(1) || (i == 0 && f == 1) {
                One
            } else {
                Other
            }
        }
        "ak" | "bho" | "csw" | "guw" | "ln" | "mg" | "nso" | "pa" | "ti" | "wa" => {
            if n_in(0, 1) {
                One
            } else {
                Other
            }
        }
        "tzm" => {
            if n_in(0, 1) || n_in(11, 99) {
                One
            } else {
                Other
            }
        }
        "af" | "an" | "asa" | "az" | "bal" | "bem" | "bez" | "bg" | "brx" | "ce" | "cgg"
        | "chr" | "ckb" | "dv" | "ee" | "el" | "eo" | "eu" | "fo" | "fur" | "gsw" | "ha"
        | "haw" | "hu" | "jgo" | "jmc" | "ka" | "kaj" | "kcg" | "kk" | "kkj" | "kl" | "ks"
        | "ksb" | "ku" | "ky" | "lb" | "lg" | "mas" | "mgo" | "ml" | "mn" | "mr" | "nah" | "nb"
        | "nd" | "ne" | "nn" | "nnh" | "no" | "nr" | "ny" | "nyn" | "om" | "or" | "os" | "pap"
        | "ps" | "rm" | "rof" | "rwk" | "saq" | "sd" | "sdh" | "seh" | "sn" | "so" | "sq"
        | "ss" | "ssy" | "st" | "syr" | "ta" | "te" | "teo" | "tig" | "tk" | "tn" | "tr" | "ts"
        | "ug" | "uz" | "ve" | "vo" | "vun" | "wae" | "xh" | "xog" => {
            if n_is(1) {
                One
            } else {
                Other
            }
        }
        "da" => {
            if n_is(1) || (f != 0 && (i == 0 || i == 1)) {
                One
            } else {
                Other
            }
        }
        "is" => {
            if (f == 0 && i % 10 == 1 && i % 100 != 11) || (f % 10 == 1 && f % 100 != 11) {
                One
            } else {
                Other
            }
        }
        "mk" => {
            if (v == 0 && i % 10 == 1 && i % 100 != 11) || (f % 10 == 1 && f % 100 != 11) {
                One
            } else {
                Other
            }
        }
        "ceb" | "fil" | "tl" => {
            if (v == 0 && within(i, 1, 3))
                || (v == 0 && !matches!(i % 10, 4 | 6 | 9))
                || (v != 0 && !matches!(f % 10, 4 | 6 | 9))
            {
                One
            } else {
                Other
            }
        }
        "lv" | "prg" => {
            if n_mod_in(10, 0, 0) || n_mod_in(100, 11, 19) || (v == 2 && within(f % 100, 11, 19)) {
                Zero
            } else if (n_mod_in(10, 1, 1) && !n_mod_in(100, 11, 11))
                || (v == 2 && f % 10 == 1 && f % 100 != 11)
                || (v != 2 && f % 10 == 1)
            {
                One
            } else {
                Other
            }
        }
        "lag" => {
            if n_is(0) {
                Zero
            } else if i == 0 || i == 1 {
                One
            } else {
                Other
            }
        }
        "blo" | "cv" | "ksh" => {
            if n_is(0) {
                Zero
            } else if n_is(1) {
                One
            } else {
                Other
            }
        }
        "he" | "iw" => {
            if (i == 1 && v == 0) || (i == 0 && v != 0) {
                One
            } else if i == 2 && v == 0 {
                Two
            } else {
                Other
            }
        }
        "iu" | "naq" | "sat" | "se" | "sma" | "smi" | "smj" | "smn" | "sms" => {
            if n_is(1) {
                One
            } else if n_is(2) {
                Two
            } else {
                Other
            }
        }
        "shi" => {
            if i == 0 || n_is(1) {
                One
            } else if n_in(2, 10) {
                Few
            } else {
                Other
            }
        }
        "mo" | "ro" => {
            if i == 1 && v == 0 {
                One
            } else if v != 0 || n_is(0) || (!n_is(1) && n_mod_in(100, 1, 19)) {
                Few
            } else {
                Other
            }
        }
        "bs" | "hr" | "sh" | "sr" => {
            if (v == 0 && i % 10 == 1 && i % 100 != 11) || (f % 10 == 1 && f % 100 != 11) {
                One
            } else if (v == 0 && within(i % 10, 2, 4) && !within(i % 100, 12, 14))
                || (within(f % 10, 2, 4) && !within(f % 100, 12, 14))
            {
                Few
            } else {
                Other
            }
        }
        "gd" => {
            if n_is(1) || n_is(11) {
                One
            } else if n_is(2) || n_is(12) {
                Two
            } else if n_in(3, 10) || n_in(13, 19) {
                Few
            } else {
                Other
            }
        }
        "sl" => {
            if v == 0 && i % 100 == 1 {
                One
            } else if v == 0 && i % 100 == 2 {
                Two
            } else if (v == 0 && within(i % 100, 3, 4)) || v != 0 {
                Few
            } else {
                Other
            }
        }
        "dsb" | "hsb" => {
            if (v == 0 && i % 100 == 1) || f % 100 == 1 {
                One
            } else if (v == 0 && i % 100 == 2) || f % 100 == 2 {
                Two
            } else if (v == 0 && within(i % 100, 3, 4)) || within(f % 100, 3, 4) {
                Few
            } else {
                Other
            }
        }
        "cs" | "sk" => {
            if i == 1 && v == 0 {
                One
            } else if within(i, 2, 4) && v == 0 {
                Few
            } else if v != 0 {
                Many
            } else {
                Other
            }
        }
        "pl" => {
            if i == 1 && v == 0 {
                One
            } else if v == 0 && within(i % 10, 2, 4) && !within(i % 100, 12, 14) {
                Few
            } else if (v == 0 && i != 1 && within(i % 10, 0, 1))
                || (v == 0 && within(i % 10, 5, 9))
                || (v == 0 && within(i % 100, 12, 14))
            {
                Many
            } else {
                Other
            }
        }
        "be" => {
            if n_mod_in(10, 1, 1) && !n_mod_in(100, 11, 11) {
                One
            } else if n_mod_in(10, 2, 4) && !n_mod_in(100, 12, 14) {
                Few
            } else if n_mod_in(10, 0, 0) || n_mod_in(10, 5, 9) || n_mod_in(100, 11, 14) {
                Many
            } else {
                Other
            }
        }
        "lt" => {
            if n_mod_in(10, 1, 1) && !n_mod_in(100, 11, 19) {
                One
            } else if n_mod_in(10, 2, 9) && !n_mod_in(100, 11, 19) {
                Few
            } else if f != 0 {
                Many
            } else {
                Other
            }
        }
        "sgs" => {
            if n_mod_in(10, 1, 1) && !n_mod_in(100, 11, 11) {
                One
            } else if n_is(2) {
                Two
            } else if n_mod_in(10, 2, 9) && !n_mod_in(100, 11, 19) {
                Few
            } else if f != 0 {
                Many
            } else {
                Other
            }
        }
        "ru" | "uk" => {
            if v == 0 && i % 10 == 1 && i % 100 != 11 {
                One
            } else if v == 0 && within(i % 10, 2, 4) && !within(i % 100, 12, 14) {
                Few
            } else if v == 0 && (i % 10 == 0 || within(i % 10, 5, 9) || within(i % 100, 11, 14)) {
                Many
            } else {
                Other
            }
        }
        "br" => {
            if n_mod_in(10, 1, 1) && !n.is_some_and(|n| matches!(n % 100, 11 | 71 | 91)) {
                One
            } else if n_mod_in(10, 2, 2) && !n.is_some_and(|n| matches!(n % 100, 12 | 72 | 92)) {
                Two
            } else if n.is_some_and(|n| {
                matches!(n % 10, 3 | 4 | 9)
                    && !(within(n % 100, 10, 19)
                        || within(n % 100, 70, 79)
                        || within(n % 100, 90, 99))
            }) {
                Few
            } else if n.is_some_and(|n| n != 0 && n % 1_000_000 == 0) {
                Many
            } else {
                Other
            }
        }
        "mt" => {
            if n_is(1) {
                One
            } else if n_is(2) {
                Two
            } else if n_is(0) || n_mod_in(100, 3, 10) {
                Few
            } else if n_mod_in(100, 11, 19) {
                Many
            } else {
                Other
            }
        }
        "ga" => {
            if n_is(1) {
                One
            } else if n_is(2) {
                Two
            } else if n_in(3, 6) {
                Few
            } else if n_in(7, 10) {
                Many
            } else {
                Other
            }
        }
        "gv" => {
            if v == 0 && i % 10 == 1 {
                One
            } else if v == 0 && i % 10 == 2 {
                Two
            } else if v == 0 && matches!(i % 100, 0 | 20 | 40 | 60 | 80) {
                Few
            } else if v != 0 {
                Many
            } else {
                Other
            }
        }
        "kw" => {
            if n_is(0) {
                Zero
            } else if n_is(1) {
                One
            } else if n.is_some_and(|n| {
                matches!(n % 100, 2 | 22 | 42 | 62 | 82)
                    || (n % 1000 == 0
                        && (within(n % 100_000, 1000, 20_000)
                            || matches!(n % 100_000, 40_000 | 60_000 | 80_000)))
                    || (n != 0 && n % 1_000_000 == 100_000)
            }) {
                Two
            } else if n.is_some_and(|n| matches!(n % 100, 3 | 23 | 43 | 63 | 83)) {
                Few
            } else if n.is_some_and(|n| n != 1 && matches!(n % 100, 1 | 21 | 41 | 61 | 81)) {
                Many
            } else {
                Other
            }
        }
        "ar" | "ars" => {
            if n_is(0) {
                Zero
            } else if n_is(1) {
                One
            } else if n_is(2) {
                Two
            } else if n_mod_in(100, 3, 10) {
                Few
            } else if n_mod_in(100, 11, 99) {
                Many
            } else {
                Other
            }
        }
        "cy" => {
            if n_is(0) {
                Zero
            } else if n_is(1) {
                One
            } else if n_is(2) {
                Two
            } else if n_is(3) {
                Few
            } else if n_is(6) {
                Many
            } else {
                Other
            }
        }
        // An unusual folder name the table does not know: English rules are better than none.
        _ => {
            if i == 1 && v == 0 {
                One
            } else {
                Other
            }
        }
    }
}

/// `new Intl.PluralRules(lang).select(count)`.
// PORT-NOTE: Intl.PluralRules has no std equivalent, so the CLDR cardinal rules are written out in plural_rule().
// Two deliberate differences: a code written with '_' ("pt_BR") gets its own language's rules (Intl rejected it and
// the TS fell back to English), and a well-formed code CLDR has no rules for gets English rules (Intl used the
// system's default locale). The TS cache of Intl.PluralRules objects is not needed: the lookup is a `match`.
fn plural_category(lang: &str, count: f64) -> PluralCategory {
    let Some(operands) = Operands::of(count) else {
        // NaN and the infinities.
        return PluralCategory::Other;
    };
    let tag = lang.trim().replace('_', "-").to_lowercase();
    let mut subtags = tag.split('-');
    let base = subtags.next().unwrap_or("");
    let european_portuguese = base == "pt" && subtags.any(|s| s == "pt");
    plural_rule(base, european_portuguese, &operands)
}

/// The plural forms to try for `key` with `count`, most specific first: key_<category> (CLDR plural rules: zero,
/// one, two, few, many, other), then key_other, then the bare key.
pub fn plural_keys(lang: &str, key: &str, count: f64) -> Vec<String> {
    let category = plural_category(lang, count);
    let mut keys = vec![format!("{key}_{}", category.as_str())];
    if category != PluralCategory::Other {
        keys.push(format!("{key}_other"));
    }
    keys.push(key.to_string());
    keys
}

/// Fill {name} placeholders; a placeholder without a value stays as written, so the gap is visible.
pub fn interpolate(text: &str, vars: Option<&TranslateVars>) -> String {
    let Some(vars) = vars else {
        return text.to_string();
    };
    PLACEHOLDER
        .replace_all(text, |caps: &regex::Captures<'_>| {
            match vars.get(&caps[1]) {
                Some(value) => value.to_string(),
                None => caps[0].to_string(),
            }
        })
        .into_owned()
}

/// The {name} placeholders a string uses.
pub fn placeholders(text: &str) -> Vec<String> {
    PLACEHOLDER
        .captures_iter(text)
        .map(|m| m[1].to_string())
        .collect()
}

/// Told about a key no language has (see [`create_translator_from`]).
pub type MissingKeyReporter = Arc<dyn Fn(&str) + Send + Sync>;

fn lookup<'a>(
    messages: Option<&'a IndexMap<String, String>>,
    msg_lang: &str,
    key: &str,
    vars: Option<&TranslateVars>,
) -> Option<&'a String> {
    let messages = messages?;
    if let Some(TranslateVar::Number(count)) = vars.and_then(|v| v.get("count")) {
        return plural_keys(msg_lang, key, *count)
            .iter()
            .find_map(|candidate| messages.get(candidate));
    }
    messages.get(key)
}

/// A translator for `lang` over `catalogs`: the language's string, else English's, else the key itself (and
/// `on_missing`, for a key English does not have either).
pub fn create_translator_from(
    catalogs: &IndexMap<String, Catalog>,
    lang: &str,
    on_missing: Option<MissingKeyReporter>,
) -> Translate {
    // The translator outlives the borrow of `catalogs`: it keeps its own copy of the two languages it reads.
    let own: Option<Arc<IndexMap<String, String>>> = if lang != SOURCE_LANGUAGE {
        catalogs.get(lang).map(|c| Arc::new(c.messages.clone()))
    } else {
        None
    };
    let source: Option<Arc<IndexMap<String, String>>> = catalogs
        .get(SOURCE_LANGUAGE)
        .map(|c| Arc::new(c.messages.clone()));
    let lang = lang.to_string();
    Arc::new(move |key: &str, vars: Option<&TranslateVars>| -> String {
        let text = if lang != SOURCE_LANGUAGE {
            lookup(own.as_deref(), &lang, key, vars)
        } else {
            None
        }
        .or_else(|| lookup(source.as_deref(), SOURCE_LANGUAGE, key, vars));
        match text {
            Some(text) => interpolate(text, vars),
            None => {
                if let Some(report) = &on_missing {
                    report(key);
                }
                key.to_string()
            }
        }
    })
}
