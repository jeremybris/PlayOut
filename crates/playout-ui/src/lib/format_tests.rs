use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use playout_shared::types::{GameMetadata, GameMetadataReviewScoreSource};

use super::format::intl::{date_parse, js_round, js_slice_to, js_trim};
use super::format::*;
use crate::testing::ui_test;

/// `new Date(2026, 9, day, hour, minute)`.
fn october(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(2026, 10, day, hour, minute, 0)
        .unwrap()
}

// formatPlaytime

#[test]
fn uses_minutes_under_an_hour_and_one_decimal_hours_above() {
    ui_test(async {
        assert_eq!(format_playtime(Some(0)), "0 min");
        assert_eq!(format_playtime(Some(45)), "45 min");
        assert_eq!(format_playtime(Some(60)), "1 hour");
        assert_eq!(format_playtime(Some(1176)), "19.6 hours");
        assert_eq!(format_playtime(Some(564)), "9.4 hours");
        assert_eq!(format_playtime(Some(120)), "2 hours");
    });
}

#[test]
fn tolerates_missing_and_negative_values() {
    ui_test(async {
        assert_eq!(format_playtime(None), "0 min");
        assert_eq!(format_playtime(Some(-5)), "0 min");
    });
}

// formatReviewScore

#[test]
fn shows_steams_score_as_a_percentage_igdbs_out_of_100_and_a_dash_when_there_is_none() {
    use GameMetadataReviewScoreSource::{Gmr, Igdb, Steam};
    ui_test(async {
        assert_eq!(format_review_score(Some(93.0), Some(Steam)), "93%");
        assert_eq!(format_review_score(Some(84.4), Some(Igdb)), "84");
        assert_eq!(format_review_score(Some(95.6), Some(Gmr)), "96");
        assert_eq!(format_review_score(None, None), "—");
        assert_eq!(format_review_score(Some(0.0), Some(Steam)), "—");
        assert_eq!(review_score_label(), "Reviews");
        assert_eq!(stars_for(84.0), 4.2);
        assert_eq!(stars_for(100.0), 5.0);
        assert_eq!(stars_for(93.0), 4.7);
        assert_eq!(stars_for(150.0), 5.0);
        assert_eq!(stars_for(-3.0), 0.0);
    });
}

// formatHoursShort

#[test]
fn formats_hours_with_the_hrs_suffix() {
    ui_test(async {
        assert_eq!(format_hours_short(Some(7.6)), "7.6 hrs");
        assert_eq!(format_hours_short(Some(10.4)), "10.4 hrs");
        assert_eq!(format_hours_short(Some(1.0)), "1 hr");
        assert_eq!(format_hours_short(Some(14.0)), "14 hrs");
        assert_eq!(format_hours_short(None), "—");
        assert_eq!(format_hours_short(Some(f64::NAN)), "—");
    });
}

// parseDate / formatDate

#[test]
fn parses_the_three_release_date_precisions_and_iso_timestamps() {
    let precision = |text: &str| parse_date(Some(text)).map(|parsed| parsed.precision);
    assert_eq!(precision("2020"), Some(DatePrecision::Year));
    assert_eq!(precision("2020-07"), Some(DatePrecision::Month));
    assert_eq!(precision("2020-07-28"), Some(DatePrecision::Day));
    assert_eq!(
        precision("2026-10-28T19:30:00.000Z"),
        Some(DatePrecision::Day)
    );
    assert_eq!(precision(""), None);
    assert_eq!(precision("not a date"), None);
    assert_eq!(precision("2020-13"), None);
}

#[test]
fn formats_by_style_and_keeps_partial_precision() {
    let text = |value: &str, style: DateStyle| format_date(Some(value), Some(style), Some("en-US"));
    assert_eq!(text("2020-07-28", DateStyle::Short), "7/28/2020");
    assert_eq!(text("2020-07-28", DateStyle::Medium), "Jul 28, 2020");
    assert_eq!(text("2020-07-28", DateStyle::Long), "July 28, 2020");
    assert_eq!(text("2020-07-28", DateStyle::Year), "2020");
    assert_eq!(text("2020-07", DateStyle::Medium), "Jul 2020");
    assert_eq!(text("2020", DateStyle::Long), "2020");
    assert_eq!(format_date(None, None, None), "");
}

// formatClock

#[test]
fn formats_12_hour_and_24_hour_clocks() {
    let date = october(29, 7, 31);
    assert_eq!(format_clock(date, false, Some("en-US")), "7:31 AM");
    assert_eq!(format_clock(date, true, Some("en-US")), "07:31");
    assert_eq!(
        format_clock(october(29, 15, 5), true, Some("en-US")),
        "15:05"
    );
}

// releaseYear

#[test]
fn reads_the_year_from_any_precision() {
    let released = |date: Option<&str>| GameMetadata {
        release_date: date.map(String::from),
        ..Default::default()
    };
    assert_eq!(
        release_year(Some(&released(Some("2020-07-28")))),
        Some(2020)
    );
    assert_eq!(release_year(Some(&released(Some("1996")))), Some(1996));
    assert_eq!(release_year(Some(&released(None))), None);
    assert_eq!(release_year(None), None);
}

// small formatters

#[test]
fn counts_percentages_megabytes_and_relative_days() {
    ui_test(async {
        assert_eq!(format_count(1, "game", None), "1 game");
        assert_eq!(format_count(12, "game", None), "12 games");
        assert_eq!(format_percent(Some(84.6)), "85%");
        assert_eq!(format_percent(None), "—");
        assert_eq!(format_megabytes(Some(512.0)), "512 MB");
        assert_eq!(format_megabytes(Some(6246.0)), "6.1 GB");
        let now = Some(october(29, 12, 0).with_timezone(&Utc));
        assert_eq!(format_relative_day(Some("2026-10-29"), now, None), "Today");
        assert_eq!(
            format_relative_day(Some("2026-10-28"), now, None),
            "Yesterday"
        );
        assert_eq!(
            format_relative_day(Some("2026-10-26"), now, None),
            "3 days ago"
        );
        assert_eq!(
            format_relative_day(Some("2026-10-01"), now, Some("en-US")),
            "10/1/2026"
        );
    });
}

// formatCompactCount

#[test]
fn shortens_counts_as_steam_charts_do() {
    assert_eq!(format_compact_count(6731.0), "6.7K");
    assert_eq!(format_compact_count(952523.0), "952.5K");
    assert_eq!(format_compact_count(1234567.0), "1.2M");
    assert_eq!(format_compact_count(40.0), "40");
    assert_eq!(format_compact_count(1000.0), "1K");
    assert_eq!(format_compact_count(-3.0), "0");
    assert_eq!(format_compact_count(f64::NAN), "—");
}

// formatPlayVsBeat

#[test]
fn puts_play_time_over_the_how_long_to_beat_time_in_hours() {
    ui_test(async {
        assert_eq!(
            format_play_vs_beat(Some(750), Some(59.0), None),
            "12.5 / 59 Hrs"
        );
        assert_eq!(
            format_play_vs_beat(Some(10050), Some(59.5), None),
            "167.5 / 59.5 Hrs"
        );
        assert_eq!(format_play_vs_beat(Some(120), Some(1.0), None), "2 / 1 Hr");
    });
}

#[test]
fn short_a_compact_stats_row_whole_hours_from_ten_up() {
    ui_test(async {
        let text =
            |minutes: i64, beat: f64| format_play_vs_beat(Some(minutes), Some(beat), Some(true));
        assert_eq!(text(10738, 53.3), "179 / 53 Hrs");
        assert_eq!(text(750, 9.5), "13 / 9.5 Hrs");
        assert_eq!(text(300, 8.5), "5 / 8.5 Hrs");
        assert_eq!(text(45, 26.0), "45 Min / 26 Hrs");
    });
}

#[test]
fn uses_minutes_under_an_hour_played() {
    ui_test(async {
        assert_eq!(
            format_play_vs_beat(Some(45), Some(26.0), None),
            "45 Min / 26 Hrs"
        );
        assert_eq!(
            format_play_vs_beat(Some(0), Some(26.0), None),
            "0 Min / 26 Hrs"
        );
    });
}

#[test]
fn is_the_play_time_alone_without_an_hltb_time() {
    ui_test(async {
        assert_eq!(format_play_vs_beat(Some(750), None, None), "12.5 Hours");
        assert_eq!(format_play_vs_beat(Some(30), Some(0.0), None), "30 Min");
        assert_eq!(format_play_vs_beat(Some(60), None, None), "1 Hour");
    });
}

// The parts that were the JavaScript engine's. Every expected text below is what Node 24 answers.

#[test]
fn writes_dates_and_times_as_intl_does_in_other_languages() {
    let text = |value: &str, style: DateStyle, locale: &str| {
        format_date(Some(value), Some(style), Some(locale))
    };
    assert_eq!(text("2020-07-04", DateStyle::Short, "de"), "4.7.2020");
    assert_eq!(text("2020-07", DateStyle::Medium, "de-DE"), "Juli 2020");
    assert_eq!(text("2020-07-04", DateStyle::Medium, "ja"), "2020/07/04");
    assert_eq!(text("2020-07-04", DateStyle::Short, "th"), "4/7/2563");
    assert_eq!(text("2020-07-04", DateStyle::Short, "fa"), "۱۳۹۹/۴/۱۴");
    // Scottish Gaelic writes the year of the week.
    assert_eq!(text("2021-01-03", DateStyle::Medium, "gd"), "3mh Faoi 2021");
    // An unknown language is English, as is one that is not there.
    assert_eq!(text("2020-07-04", DateStyle::Short, "xx-YY"), "7/4/2020");
}

#[test]
fn writes_a_date_with_the_months_short_name_as_intl_does_in_other_languages() {
    let date = Local.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
    for (locale, text) in [
        ("en-US", "Nov 2, 2026"),
        ("de-DE", "2. Nov. 2026"),
        ("ja", "2026年11月2日"),
        ("ko", "2026년 11월 2일"),
        // Its other dates are written as in "es"; this one is not.
        ("es-DO", "2 nov de 2026"),
        ("es-CL", "2 nov 2026"),
        ("gd", "2 Samh 2026"),
        ("fa", "۱۱ آبان ۱۴۰۵"),
        ("th", "2 พ.ย. 2569"),
        ("xx-YY", "Nov 2, 2026"),
    ] {
        assert_eq!(
            format_medium_text_date(date, Some(locale)),
            text,
            "{locale}"
        );
    }
}

#[test]
fn shortens_a_count_that_rounds_up_to_the_next_unit() {
    assert_eq!(format_compact_count(999_949.0), "999.9K");
    assert_eq!(format_compact_count(999_950.0), "1M");
    assert_eq!(format_compact_count(999.0), "999");
}

#[test]
fn writes_byte_counts() {
    const GB: i64 = 1024 * 1024 * 1024;
    assert_eq!(format_bytes(0), "1 MB");
    assert_eq!(format_bytes(300 * 1024 * 1024), "300 MB");
    assert_eq!(format_bytes(GB), "1.0 GB");
    // A tie: toFixed rounds it up.
    assert_eq!(format_bytes(GB + GB / 4), "1.3 GB");
    assert_eq!(format_bytes(42 * GB), "42 GB");
}

#[test]
fn parses_dates_as_date_parse_does() {
    let utc = |y, m, d, h, min| {
        let at = NaiveDate::from_ymd_opt(y, m, d).and_then(|date| date.and_hms_opt(h, min, 0));
        at.map(|at| at.and_utc())
    };
    let local = |y, m, d, h, min| {
        let at = Local.with_ymd_and_hms(y, m, d, h, min, 0).earliest();
        at.map(|at| at.with_timezone(&Utc))
    };
    assert_eq!(date_parse("2020-07-28"), utc(2020, 7, 28, 0, 0));
    assert_eq!(date_parse("2020-07-28T10:30"), local(2020, 7, 28, 10, 30));
    assert_eq!(
        date_parse("2020-07-28T10:30:00+02:00"),
        utc(2020, 7, 28, 8, 30)
    );
    assert_eq!(date_parse("Jul 28, 2020"), local(2020, 7, 28, 0, 0));
    assert_eq!(
        date_parse("28 July 2020 3:05 PM"),
        local(2020, 7, 28, 15, 5)
    );
    assert_eq!(
        date_parse("Tue, 28 Jul 2020 10:30:00 GMT"),
        utc(2020, 7, 28, 10, 30)
    );
    assert_eq!(date_parse("7/28/2020"), local(2020, 7, 28, 0, 0));
    assert_eq!(date_parse("July 2020"), local(2020, 7, 1, 0, 0));
    assert_eq!(date_parse("Jan 5"), local(2001, 1, 5, 0, 0));
    assert_eq!(date_parse("Q4 2025"), None);
    assert_eq!(date_parse("soon"), None);
}

#[test]
fn takes_and_refuses_the_loose_dates_v8_does() {
    let utc = |h, min, s, ms| {
        let day = NaiveDate::from_ymd_opt(2020, 7, 28);
        let at = day.and_then(|day| day.and_hms_milli_opt(h, min, s, ms));
        at.map(|at| at.and_utc())
    };
    let local = |h, min| {
        let at = Local.with_ymd_and_hms(2020, 7, 28, h, min, 0).earliest();
        at.map(|at| at.with_timezone(&Utc))
    };
    // White space around an ISO date makes it a loose one: local.
    assert_eq!(date_parse(" 2020-07-28"), local(0, 0));
    assert_eq!(date_parse("2020-07-28 "), local(0, 0));
    assert_eq!(date_parse("28-Jul-2020"), local(0, 0));
    assert_eq!(date_parse("Jul (a (b) 9) 28 2020"), local(0, 0));
    assert_eq!(date_parse("Jul 28 2020 0:30 PM"), local(12, 30));
    assert_eq!(date_parse("28 Jul 2020 10:30 +0200"), utc(8, 30, 0, 0));
    assert_eq!(date_parse("Jul 28 2020 10:30 PDT"), utc(17, 30, 0, 0));
    assert_eq!(date_parse("2020-07-28T10:30:00.0123Z"), utc(10, 30, 0, 12));
    for text in [
        "28 Jul 2020 Tue",
        "Jul 28 2020 +2",
        "Oct 5 - 2020",
        "Jul 28 2020 13:30 PM",
        "2020 – 2021",
        "2020-07-28T10:30:00,5Z",
        "2020-07-28T10:30Z x",
        "99999999999",
        "",
    ] {
        assert_eq!(date_parse(text), None, "{text}");
    }
}

#[test]
fn rounds_trims_and_cuts_as_javascript_does() {
    assert_eq!(js_round(2.5), 3.0);
    assert_eq!(js_round(-2.5), -2.0);
    assert_eq!(js_round(0.49999999999999994), 0.0);
    assert_eq!(js_trim("\u{feff} a b \n"), "a b");
    assert_eq!(js_slice_to("a😀b", 3), "a😀");
    assert_eq!(js_slice_to("a😀b", 2), "a");
}
