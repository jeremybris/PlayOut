//! What format.ts and its neighbours took from the JavaScript engine: `Intl.DateTimeFormat`, `Date.parse`,
//! `Math.round`, `String.trim` and `String.slice` (`localeCompare` is in lib/platforms.rs).
//!
//! PORT-NOTE: dates and times are written from assets/lib/date-formats.json, which tools/gen_date_formats.mjs takes
//! from Node's own Intl (the ICU and CLDR Chromium has), so every language gets exactly the text it had. The ICU4X
//! crate was tried first: it pads digits and picks month names differently in many languages ("07/2020" for the
//! German "Juli 2020").

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, Timelike};
use serde::Deserialize;

/// JS white space: what `trim()` removes and `\s` matches (Rust's `char::is_whitespace` has U+0085 and not U+FEFF).
pub(crate) fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// JS `text.trim()`.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// JS `text.slice(0, max)`: at most `max` UTF-16 units. A character that would be cut in half is left out (JS kept
/// half of it, which no Rust string can hold).
pub(crate) fn js_slice_to(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..at];
        }
    }
    text
}

/// JS `Math.round`: halves go up (Rust's `round` takes them away from zero).
pub(crate) fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// The language `Intl` used without a `locale`: the one the system's own UI is in.
pub(crate) use playout_shared::i18n::system_locale;

/// The kinds of dates and times date-formats.json has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `{ month: 'numeric', day: 'numeric', year: 'numeric' }`
    Short,
    /// `{ dateStyle: 'medium' }`
    Medium,
    /// `{ day: 'numeric', month: 'short', year: 'numeric' }`
    MediumText,
    /// `{ dateStyle: 'long' }`
    Long,
    /// `{ month: 'numeric', year: 'numeric' }`
    MonthShort,
    /// `{ month: 'short', year: 'numeric' }`
    MonthLong,
    /// `{ hour: '2-digit', minute: '2-digit', hourCycle: 'h23' }`
    Clock24,
    /// `{ hour: 'numeric', minute: '2-digit', hour12: true }`
    Clock12,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocaleFormats {
    /// The digits 0-9, when they are others.
    digits: Option<String>,
    #[serde(default)]
    calendar: Calendar,
    short: String,
    medium: String,
    long: String,
    month_short: String,
    month_long: String,
    clock24: String,
    clock12: String,
    /// The word for the part of the day: morning and afternoon, or one for each hour.
    periods: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Calendar {
    #[default]
    Gregory,
    Buddhist,
    Persian,
}

#[derive(Debug, Deserialize)]
struct DateFormats {
    /// [`Kind::MediumText`] by language, where it is not that language's `medium`.
    #[serde(rename = "mediumText")]
    medium_text: HashMap<String, String>,
    months: Vec<Vec<String>>,
    locales: HashMap<String, LocaleFormats>,
}

static FORMATS: LazyLock<DateFormats> = LazyLock::new(|| {
    let mut formats: DateFormats =
        serde_json::from_str(include_str!("../../../assets/lib/date-formats.json"))
            .expect("the embedded date-formats.json");
    formats.locales = formats
        .locales
        .drain()
        .map(|(tag, entry)| (tag.to_lowercase(), entry))
        .collect();
    formats.medium_text = formats
        .medium_text
        .drain()
        .map(|(tag, pattern)| (tag.to_lowercase(), pattern))
        .collect();
    formats
});

/// The tag the tables have `locale` under. "de-DE-u-co-phonebk", "en-US.UTF-8": the language alone.
fn tag_of(locale: &str) -> String {
    let tag = locale.replace('_', "-").to_lowercase();
    let tag = tag.split("-u-").next().unwrap_or("");
    tag.split(['.', '@']).next().unwrap_or("").to_string()
}

/// The [`Kind::MediumText`] pattern of `locale`, found as [`formats_of`] finds the others.
fn medium_text_of(locale: &str) -> &'static String {
    let tag = tag_of(locale);
    let mut tag = tag.as_str();
    loop {
        if let Some(pattern) = FORMATS.medium_text.get(tag) {
            return pattern;
        }
        if let Some(formats) = FORMATS.locales.get(tag) {
            return &formats.medium;
        }
        match tag.rfind('-') {
            Some(cut) => tag = &tag[..cut],
            None => return &FORMATS.locales["en"].medium,
        }
    }
}

/// The formats of `locale`, else of its shorter tags ("es-CL" -> "es"), as Intl's lookup did; else English.
fn formats_of(locale: &str) -> &'static LocaleFormats {
    let tag = tag_of(locale);
    let mut tag = tag.as_str();
    loop {
        if let Some(formats) = FORMATS.locales.get(tag) {
            return formats;
        }
        match tag.rfind('-') {
            Some(cut) => tag = &tag[..cut],
            None => return &FORMATS.locales["en"],
        }
    }
}

/// A Gregorian date in the Persian calendar (year, month, day), by its 33-year cycle: right for 1178-1633 AP, the
/// years 1799 to 2254.
fn persian_date(date: NaiveDate) -> (i64, u32, u32) {
    const DAYS_BEFORE: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let year = i64::from(date.year());
    let leap_year = if date.month() > 2 { year + 1 } else { year };
    let mut days = 355_666 + 365 * year + (leap_year + 3).div_euclid(4)
        - (leap_year + 99).div_euclid(100)
        + (leap_year + 399).div_euclid(400)
        + i64::from(date.day())
        + DAYS_BEFORE[date.month0() as usize];
    let mut persian_year = -1595 + 33 * days.div_euclid(12_053);
    days = days.rem_euclid(12_053);
    persian_year += 4 * (days / 1461);
    days %= 1461;
    if days > 365 {
        persian_year += (days - 1) / 365;
        days = (days - 1) % 365;
    }
    let (month, day) = if days < 186 {
        (1 + days / 31, 1 + days % 31)
    } else {
        (7 + (days - 186) / 30, 1 + (days - 186) % 30)
    };
    (persian_year, month as u32, day as u32)
}

/// `new Intl.DateTimeFormat(locale, <kind>).format(at)`, `locale` None: the system's.
pub(super) fn format_date_time(at: NaiveDateTime, kind: Kind, locale: Option<&str>) -> String {
    let locale = locale.unwrap_or_else(|| system_locale());
    let formats = formats_of(locale);
    let pattern = match kind {
        Kind::Short => &formats.short,
        Kind::Medium => &formats.medium,
        Kind::MediumText => medium_text_of(locale),
        Kind::Long => &formats.long,
        Kind::MonthShort => &formats.month_short,
        Kind::MonthLong => &formats.month_long,
        Kind::Clock24 => &formats.clock24,
        Kind::Clock12 => &formats.clock12,
    };
    let (year, month, day) = match formats.calendar {
        Calendar::Gregory => (i64::from(at.year()), at.month(), at.day()),
        Calendar::Buddhist => (i64::from(at.year()) + 543, at.month(), at.day()),
        Calendar::Persian => persian_date(at.date()),
    };
    let digits: Option<Vec<char>> = formats
        .digits
        .as_ref()
        .map(|digits| digits.chars().collect());
    let number = |value: i64, width: usize| -> String {
        let text = format!("{value:0width$}");
        match &digits {
            Some(digits) => text
                .chars()
                .map(|c| {
                    c.to_digit(10)
                        .and_then(|n| digits.get(n as usize).copied())
                        .unwrap_or(c)
                })
                .collect(),
            None => text,
        }
    };
    let hour = i64::from(at.hour());
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };

    let mut out = String::new();
    let mut rest = pattern.as_str();
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let field_and_rest = &rest[open + 1..];
        let Some(close) = field_and_rest.find('}') else {
            break;
        };
        let field = &field_and_rest[..close];
        rest = &field_and_rest[close + 1..];
        let text = match field {
            "y" => number(year, 1),
            "yy" => number(year.rem_euclid(100), 2),
            "Y" => number(i64::from(at.iso_week().year()), 1),
            "M" | "MM" => number(i64::from(month), field.len()),
            "d" | "dd" => number(i64::from(day), field.len()),
            "H" | "HH" => number(hour, field.len()),
            "h" | "hh" => number(hour12, field.len()),
            "K" | "KK" => number(hour % 12, field.len()),
            "mm" => number(i64::from(at.minute()), 2),
            "a" => match formats.periods.len() {
                24 => formats.periods[at.hour() as usize].clone(),
                _ => formats
                    .periods
                    .get(usize::from(at.hour() >= 12))
                    .cloned()
                    .unwrap_or_default(),
            },
            // {N3}: the month's name in list 3.
            _ => field
                .strip_prefix('N')
                .and_then(|index| index.parse::<usize>().ok())
                .and_then(|index| FORMATS.months.get(index))
                .and_then(|names| names.get(month as usize - 1))
                .cloned()
                .unwrap_or_default(),
        };
        out.push_str(&text);
    }
    out.push_str(rest);
    out
}

/// A local wall clock time as an instant, as `new Date(y, m, d, ...)` reads it: the first of the two when the clock
/// is put back, and the time after the gap when it is put forward.
pub(super) fn from_local(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    playout_shared::js_date::local_instant(&naive).map(|at| at.with_timezone(&Local))
}

/// A day whose number may run past the month's end (February 31 is March 3), as in JS.
pub(super) fn day_of(year: i32, month: u32, day: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, 1)?.checked_add_signed(Duration::days(i64::from(day) - 1))
}

/// JS `Date.parse`: ISO 8601 as the standard has it (a date alone is UTC, a date and time without a zone is local),
/// then the looser texts V8 takes ("Jul 28, 2020", "28 July 2020 10:00 GMT", "7/28/2020"). None: NaN.
pub(crate) use playout_shared::js_date::js_date_parse as date_parse;
