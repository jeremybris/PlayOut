//! The quick panel's date: `new Intl.DateTimeFormat(undefined, { weekday: 'long', month: 'long', day: 'numeric' })`.
//!
//! PORT-NOTE: Rust has no `Intl`. As in lib/format/intl.rs, the texts come from Node's own Intl (the ICU and CLDR
//! Chromium has): tools/gen_quick_panel_dates.mjs writes assets/screens/QuickPanel/clock-dates.json, so every language
//! gets exactly the text it had.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate};
use serde::Deserialize;

use crate::lib::format::intl::system_locale;

/// How one language writes the date.
#[derive(Debug, Deserialize)]
struct LocaleDate {
    /// The digits 0-9, when they are others.
    digits: Option<String>,
    /// Months and days of the Persian calendar.
    #[serde(default)]
    persian: bool,
    /// {E} the weekday, {M} the month, {d} / {dd} the day.
    pattern: String,
    /// The weekdays' list in `names`, Sunday first.
    weekdays: usize,
    /// The months' list in `names`; None: the month is written as a number.
    months: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ClockDates {
    names: Vec<Vec<String>>,
    locales: HashMap<String, LocaleDate>,
}

static DATES: LazyLock<ClockDates> = LazyLock::new(|| {
    let mut dates: ClockDates = serde_json::from_str(include_str!(
        "../../../assets/screens/QuickPanel/clock-dates.json"
    ))
    .expect("the embedded clock-dates.json");
    dates.locales = dates
        .locales
        .drain()
        .map(|(tag, entry)| (tag.to_lowercase(), entry))
        .collect();
    dates
});

/// The entry of `locale`, else of its shorter tags ("es-CL" -> "es"), as Intl's lookup did; else English.
fn entry_of(locale: &str) -> &'static LocaleDate {
    let tag = locale.replace('_', "-").to_lowercase();
    // "de-DE-u-co-phonebk", "en-US.UTF-8": the language alone.
    let tag = tag.split("-u-").next().unwrap_or("");
    let mut tag = tag.split(['.', '@']).next().unwrap_or("");
    loop {
        if let Some(entry) = DATES.locales.get(tag) {
            return entry;
        }
        match tag.rfind('-') {
            Some(cut) => tag = &tag[..cut],
            None => return &DATES.locales["en"],
        }
    }
}

/// The month and day of a Gregorian date in the Persian calendar, by its 33-year cycle (the rule of
/// lib/format/intl.rs, which keeps its own to itself).
fn persian_month_day(date: NaiveDate) -> (u32, u32) {
    let year = i64::from(date.year());
    let day_of_year = i64::from(date.ordinal());
    // Days since the start of a 33-year cycle; the Gregorian leap day of `year` is in its ordinal already.
    let days = 355_666 + 365 * year + (year + 3).div_euclid(4) - (year + 99).div_euclid(100)
        + (year + 399).div_euclid(400)
        + day_of_year;
    let mut days = days.rem_euclid(12_053) % 1461;
    if days > 365 {
        days = (days - 1) % 365;
    }
    let (month, day) = if days < 186 {
        (1 + days / 31, 1 + days % 31)
    } else {
        (7 + (days - 186) / 30, 1 + (days - 186) % 30)
    };
    (month as u32, day as u32)
}

/// 'Monday, December 21' in `locale` (None: the system's).
pub(super) fn format_clock_date(date: NaiveDate, locale: Option<&str>) -> String {
    let entry = entry_of(locale.unwrap_or_else(|| system_locale()));
    // The Buddhist calendar only counts its years differently.
    let (month, day) = if entry.persian {
        persian_month_day(date)
    } else {
        (date.month(), date.day())
    };
    let number = |text: String| match &entry.digits {
        Some(digits) => text
            .chars()
            .map(|c| {
                c.to_digit(10)
                    .and_then(|n| digits.chars().nth(n as usize))
                    .unwrap_or(c)
            })
            .collect(),
        None => text,
    };
    let name = |list: usize, index: u32| {
        DATES
            .names
            .get(list)
            .and_then(|names| names.get(index as usize))
            .cloned()
            .unwrap_or_default()
    };
    let month_text = match entry.months {
        Some(list) => name(list, month - 1),
        None => number(month.to_string()),
    };
    entry
        .pattern
        .replace("{dd}", &number(format!("{day:02}")))
        .replace("{d}", &number(day.to_string()))
        .replace("{M}", &month_text)
        .replace(
            "{E}",
            &name(entry.weekdays, date.weekday().num_days_from_sunday()),
        )
}

// PORT-NOTE: not in the original, whose dates the browser wrote; the expected texts are Chromium's.
#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("a date")
    }

    #[test]
    fn writes_the_weekday_month_and_day_of_each_language() {
        let day = date(2026, 12, 21);
        for (locale, text) in [
            ("en-US", "Monday, December 21"),
            ("de-DE", "Montag, 21. Dezember"),
            ("ja", "12月21日月曜日"),
            ("ru", "понедельник, 21 декабря"),
            ("eu", "abendua 21(a), astelehena"),
            ("ar-EG", "الاثنين، ٢١ ديسمبر"),
            ("fa", "دوشنبه ۳۰ آذر"),
        ] {
            assert_eq!(format_clock_date(day, Some(locale)), text, "{locale}");
        }
    }

    #[test]
    fn falls_back_to_the_shorter_tag_and_then_to_english() {
        let day = date(2026, 3, 1);
        assert_eq!(format_clock_date(day, Some("xx-YY")), "Sunday, March 1");
        assert_eq!(
            format_clock_date(day, Some("en_US.UTF-8")),
            "Sunday, March 1"
        );
    }

    #[test]
    fn persian_months_start_with_the_spring() {
        // Nowruz and the day before it, in a leap and a common year.
        assert_eq!(persian_month_day(date(2024, 3, 20)), (1, 1));
        assert_eq!(persian_month_day(date(2024, 3, 19)), (12, 29));
        assert_eq!(persian_month_day(date(2025, 3, 20)), (12, 30));
        assert_eq!(persian_month_day(date(2025, 3, 21)), (1, 1));
    }
}
