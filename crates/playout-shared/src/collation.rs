//! JavaScript's text comparison (`localeCompare`, `Intl.Collator`), for every crate (helpers of the port: no TypeScript
//! counterpart). ICU4X has the tables ICU has, compiled in.

use std::cmp::Ordering;
use std::sync::LazyLock;

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::Locale;

use crate::i18n::system_locale;

/// JS `a.localeCompare(b)`: the Unicode collation order ("a" < "B" < "é" < "f"), not the code point order, in the
/// system's language as in JS ("å" comes after "z" on a Swedish PC). Case and accents count, after the letters.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
        LazyLock::new(|| collator(Some(system_locale()), CollatorOptions::default(), false));
    COLLATOR.compare(a, b)
}

/// JS `a.localeCompare(b, 'en')`: the same on every PC.
pub fn locale_compare_en(a: &str, b: &str) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
        LazyLock::new(|| collator(Some("en"), CollatorOptions::default(), false));
    COLLATOR.compare(a, b)
}

/// JS `a.localeCompare(b, 'en', { numeric: true })`: numbers by value ("Disc 2" before "Disc 10").
pub fn locale_compare_en_numeric(a: &str, b: &str) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
        LazyLock::new(|| collator(Some("en"), CollatorOptions::default(), true));
    COLLATOR.compare(a, b)
}

/// JS `new Intl.Collator(language, { sensitivity: 'base' })`: the order of `language` (a BCP 47 code; the root order
/// for `None` or a code that is not one), case and accents ignored. JS's `undefined` is [`system_locale`].
pub fn base_collator(language: Option<&str>) -> CollatorBorrowed<'static> {
    collator(language, base_options(), false)
}

/// JS `new Intl.Collator(language, { sensitivity: 'base', numeric: true })`: [`base_collator`] with numbers by value.
pub fn numeric_base_collator(language: Option<&str>) -> CollatorBorrowed<'static> {
    collator(language, base_options(), true)
}

fn base_options() -> CollatorOptions {
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Primary);
    options
}

/// The collator of `language`, or of the root order when it is `None` or not a language code.
fn collator(
    language: Option<&str>,
    options: CollatorOptions,
    numeric: bool,
) -> CollatorBorrowed<'static> {
    let with_numeric = |mut prefs: CollatorPreferences| {
        if numeric {
            prefs.numeric_ordering = Some(CollationNumericOrdering::True);
        }
        prefs
    };
    let prefs = language
        .and_then(|code| code.parse::<Locale>().ok())
        .map(|locale| CollatorPreferences::from(&locale))
        .unwrap_or_default();
    Collator::try_new(with_numeric(prefs), options)
        .or_else(|_| Collator::try_new(with_numeric(CollatorPreferences::default()), options))
        .expect("the root collation is compiled in")
}
