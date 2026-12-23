use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Local, TimeZone, Utc};
use playout_shared::translate_vars;
use playout_shared::types::{GameMetadata, GameMetadataReviewScoreSource};
use regex::Regex;

use crate::i18n::{t, tv};
use crate::rt;

// Human formatting helpers shared by every screen. All functions are pure and locale-aware (format/intl.rs); pass an
// explicit `locale` in tests for deterministic output.

pub(crate) mod intl;

use intl::{date_parse, day_of, format_date_time, from_local, js_round, js_trim, Kind};

/// One decimal at most: 2.0 -> 2, 19.64 -> 19.6.
fn round_to_tenth(value: f64) -> f64 {
    js_round(value * 10.0) / 10.0
}

/// Trim a one-decimal number: 2.0 -> '2', 19.6 -> '19.6'.
fn one_decimal(value: f64) -> String {
    // The shortest text of a number of tenths is the one with its one decimal, or none for a whole number.
    round_to_tenth(value).to_string()
}

/// Play time in minutes -> '45 min' under an hour, otherwise '19.6 hours' ('1 hour' for exactly one).
pub fn format_playtime(minutes: Option<i64>) -> String {
    let m = minutes.unwrap_or(0).max(0);
    if m < 60 {
        return tv("lib.format.minutes", translate_vars! { "count" => m });
    }
    tv(
        "lib.format.hours",
        translate_vars! { "count" => round_to_tenth(m as f64 / 60.0) },
    )
}

/// A count shortened as Steam charts show it: 6731 -> '6.7K', 952523 -> '952.5K', 1234567 -> '1.2M', 42 -> '42'.
pub fn format_compact_count(count: f64) -> String {
    if !count.is_finite() {
        return "—".to_string();
    }
    let count = js_round(count).max(0.0) as u128;
    if count < 1000 {
        return count.to_string();
    }
    // `Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1 })`: tenths of the unit, halves up,
    // and the next unit when that makes a thousand of it (999,950 is '1M').
    const UNITS: [(u128, &str); 4] = [
        (1_000, "K"),
        (1_000_000, "M"),
        (1_000_000_000, "B"),
        (1_000_000_000_000, "T"),
    ];
    let mut shown = String::new();
    for (unit, letter) in UNITS {
        let tenths = (count * 10 + unit / 2) / unit;
        let (whole, tenth) = (tenths / 10, tenths % 10);
        shown = if tenth == 0 {
            format!("{whole}{letter}")
        } else {
            format!("{whole}.{tenth}{letter}")
        };
        if whole < 1000 {
            break;
        }
    }
    shown
}

/// Play time against a How Long To Beat time, in one unit so they compare at a glance: '12.5 / 59 Hrs'; under an hour
/// played, '45 Min / 59 Hrs'. Without an HLTB time just the play time ('12.5 Hours'). `short` (a compact stats row;
/// default false): whole hours from ten up ('179 / 53 Hrs').
pub fn format_play_vs_beat(
    minutes: Option<i64>,
    beat_hours: Option<f64>,
    short: Option<bool>,
) -> String {
    let short = short.unwrap_or(false);
    let m = minutes.unwrap_or(0).max(0);
    let played_hours = m as f64 / 60.0;
    let Some(beat_hours) = beat_hours.filter(|hours| hours.is_finite() && *hours > 0.0) else {
        // format_playtime's words with a capital, as the stat shows them ('45 Min', '12.5 Hours').
        if m < 60 {
            return tv("lib.format.minutesTitle", translate_vars! { "count" => m });
        }
        return tv(
            "lib.format.hoursTitle",
            translate_vars! { "count" => round_to_tenth(played_hours) },
        );
    };
    let hours = |h: f64| -> f64 {
        if short && h >= 10.0 {
            js_round(h)
        } else {
            round_to_tenth(h)
        }
    };
    // The beat time is the plural's count ('1 Hr', '59 Hrs').
    let count = hours(beat_hours);
    if m < 60 {
        return tv(
            "lib.format.minutesVsBeat",
            translate_vars! { "minutes" => m, "count" => count },
        );
    }
    tv(
        "lib.format.hoursVsBeat",
        translate_vars! { "played" => hours(played_hours).to_string(), "count" => count },
    )
}

/// Hours (e.g. HowLongToBeat) -> '7.6 hrs' ('1 hr' for exactly one).
pub fn format_hours_short(hours: Option<f64>) -> String {
    match hours.filter(|hours| hours.is_finite()) {
        Some(hours) => tv(
            "lib.format.hoursShort",
            translate_vars! { "count" => round_to_tenth(hours.max(0.0)) },
        ),
        None => "—".to_string(),
    }
}

/// A game's review score for its page: Steam's as '93%' (positive reviews, as the store shows it), IGDB's and Game Mag
/// Ratings' Final Score as '84' (out of 100); '—' when there is none.
pub fn format_review_score(
    score: Option<f64>,
    source: Option<GameMetadataReviewScoreSource>,
) -> String {
    let Some(score) = score.filter(|score| score.is_finite() && *score > 0.0) else {
        return "—".to_string();
    };
    let n = js_round(score.min(100.0));
    if source == Some(GameMetadataReviewScoreSource::Steam) {
        format!("{n}%")
    } else {
        n.to_string()
    }
}

/// Stars filled for a review score out of 100 (84 = 4.2 of 5 stars), to a tenth of a star.
pub fn stars_for(score: f64) -> f64 {
    js_round((score.min(100.0).max(0.0) / 20.0) * 10.0) / 10.0
}

/// The review score's label (Steam's user reviews and IGDB's user rating alike).
pub fn review_score_label() -> String {
    t("lib.format.reviews")
}

/// How [`format_date`] writes a date; 'short' when left out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateStyle {
    #[default]
    Short,
    Medium,
    Long,
    Year,
}

impl DateStyle {
    pub const fn as_str(&self) -> &'static str {
        match self {
            DateStyle::Short => "short",
            DateStyle::Medium => "medium",
            DateStyle::Long => "long",
            DateStyle::Year => "year",
        }
    }
}

impl fmt::Display for DateStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DateStyle {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "short" => Ok(DateStyle::Short),
            "medium" => Ok(DateStyle::Medium),
            "long" => Ok(DateStyle::Long),
            "year" => Ok(DateStyle::Year),
            other => Err(anyhow::anyhow!("unknown date style: {other}")),
        }
    }
}

/// How much of a [`ParsedDate`] is known: 'YYYY', 'YYYY-MM' or a full day (ISO timestamps count as full).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DatePrecision {
    Year,
    Month,
    Day,
}

impl DatePrecision {
    pub const fn as_str(&self) -> &'static str {
        match self {
            DatePrecision::Year => "year",
            DatePrecision::Month => "month",
            DatePrecision::Day => "day",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedDate {
    pub date: DateTime<Local>,
    pub precision: DatePrecision,
}

/// Parse 'YYYY', 'YYYY-MM', 'YYYY-MM-DD' or a full ISO timestamp. Date-only values are read as local dates.
pub fn parse_date(value: Option<&str>) -> Option<ParsedDate> {
    static DATE_ONLY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})(?:-([0-9]{1,2}))?(?:-([0-9]{1,2}))?$").expect("static regex")
    });
    let text = js_trim(value?);
    if let Some(m) = DATE_ONLY.captures(text) {
        let number = |i: usize| m.get(i).and_then(|part| part.as_str().parse::<u32>().ok());
        let year: i32 = m[1].parse().ok()?;
        let (month, day) = (number(2), number(3));
        if month.is_some_and(|month| !(1..=12).contains(&month))
            || day.is_some_and(|day| !(1..=31).contains(&day))
        {
            return None;
        }
        // `new Date(year, ...)` reads 0-99 as 19xx.
        let year = if year < 100 { year + 1900 } else { year };
        let date = day_of(year, month.unwrap_or(1), day.unwrap_or(1))?.and_hms_opt(0, 0, 0)?;
        return Some(ParsedDate {
            date: from_local(date)?,
            precision: match (month, day) {
                (_, Some(_)) => DatePrecision::Day,
                (Some(_), None) => DatePrecision::Month,
                (None, None) => DatePrecision::Year,
            },
        });
    }
    Some(ParsedDate {
        date: date_parse(text)?.with_timezone(&Local),
        precision: DatePrecision::Day,
    })
}

/// Format a release date or ISO timestamp. Partial dates keep their precision ('2020', 'Jul 2020'); full dates follow
/// Intl dateStyle: short '7/28/2020', medium 'Jul 28, 2020', long 'July 28, 2020'.
pub fn format_date(value: Option<&str>, style: Option<DateStyle>, locale: Option<&str>) -> String {
    let style = style.unwrap_or_default();
    let Some(ParsedDate { date, precision }) = parse_date(value) else {
        return String::new();
    };
    if style == DateStyle::Year || precision == DatePrecision::Year {
        return date.year().to_string();
    }
    let kind = match (precision, style) {
        (DatePrecision::Month, DateStyle::Short) => Kind::MonthShort,
        (DatePrecision::Month, _) => Kind::MonthLong,
        // dateStyle 'short' gives a two-digit year ('7/28/20'); the design shows the full year ('7/28/2020').
        (_, DateStyle::Short) => Kind::Short,
        (_, DateStyle::Medium) => Kind::Medium,
        (_, _) => Kind::Long,
    };
    format_date_time(date.naive_local(), kind, locale)
}

/// `date.toLocaleDateString(locale, { day: 'numeric', month: 'short', year: 'numeric' })`: 'Nov 2, 2026', '2. Nov.
/// 2026'. Not the medium style of [`format_date`] in every language (German: '02.11.2026').
pub fn format_medium_text_date<Tz: TimeZone>(date: DateTime<Tz>, locale: Option<&str>) -> String {
    format_date_time(
        date.with_timezone(&Local).naive_local(),
        Kind::MediumText,
        locale,
    )
}

/// Wall clock text for the system bar: '7:31 AM' or '07:31' when `clock24h`.
pub fn format_clock<Tz: TimeZone>(
    date: DateTime<Tz>,
    clock24h: bool,
    locale: Option<&str>,
) -> String {
    let kind = if clock24h {
        Kind::Clock24
    } else {
        Kind::Clock12
    };
    format_date_time(date.with_timezone(&Local).naive_local(), kind, locale)
}

/// Release year from `metadata.release_date`, or None when unknown.
pub fn release_year(metadata: Option<&GameMetadata>) -> Option<i32> {
    parse_date(metadata?.release_date.as_deref()).map(|parsed| parsed.date.year())
}

/// '1 game' / '12 games'. The words are the caller's (`plural`: the singular with an s when left out): code that shows
/// translated text uses a plural key instead (tv("ns.games", { count })), since other languages do not make plurals by
/// adding an s.
pub fn format_count(count: i64, singular: &str, plural: Option<&str>) -> String {
    match plural {
        _ if count == 1 => format!("{count} {singular}"),
        Some(plural) => format!("{count} {plural}"),
        None => format!("{count} {singular}s"),
    }
}

/// Relative day text for "last played": 'Today', 'Yesterday', '3 days ago', else a short date. `now`: the clock's when
/// left out.
pub fn format_relative_day(
    value: Option<&str>,
    now: Option<DateTime<Utc>>,
    locale: Option<&str>,
) -> String {
    let Some(days) = days_since(value, now) else {
        return String::new();
    };
    if days <= 0 {
        return t("lib.format.today");
    }
    if days == 1 {
        return t("lib.format.yesterday");
    }
    if days < 7 {
        return tv("lib.format.daysAgo", translate_vars! { "count" => days });
    }
    format_date(value, Some(DateStyle::Short), locale)
}

/// Calendar days from `value`'s day to `now`'s (0 = today, negative = a later day); None for no date.
pub fn days_since(value: Option<&str>, now: Option<DateTime<Utc>>) -> Option<i64> {
    let parsed = parse_date(value)?;
    let now = match now {
        Some(now) => now,
        None => DateTime::from_timestamp_millis(rt::date_now())?,
    };
    let today = now.with_timezone(&Local).date_naive();
    Some((today - parsed.date.date_naive()).num_days())
}

/// 0-100 -> '85%'.
pub fn format_percent(value: Option<f64>) -> String {
    match value.filter(|value| value.is_finite()) {
        Some(value) => format!("{}%", js_round(value) as i64),
        None => "—".to_string(),
    }
}

/// Megabytes -> '6.1 GB' / '512 MB'.
pub fn format_megabytes(mb: Option<f64>) -> String {
    match mb.filter(|mb| mb.is_finite()) {
        Some(mb) if mb >= 1024.0 => format!("{} GB", one_decimal(mb / 1024.0)),
        Some(mb) => format!("{} MB", js_round(mb) as i64),
        None => "—".to_string(),
    }
}

/// '12.4 GB' / '850 MB' for a byte count.
pub fn format_bytes(bytes: i64) -> String {
    let gb = bytes as f64 / 1024f64.powi(3);
    if gb >= 1.0 {
        return if gb < 10.0 {
            // A byte count's gigabytes and their tenfold are exact here, so this rounds as toFixed(1) does.
            format!("{:.1} GB", round_to_tenth(gb))
        } else {
            format!("{} GB", js_round(gb))
        };
    }
    format!("{} MB", js_round(bytes as f64 / 1024f64.powi(2)).max(1.0))
}
