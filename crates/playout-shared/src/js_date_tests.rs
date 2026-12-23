//! Tests of js_date.rs (no TypeScript counterpart): each expectation is what `Date.parse` gives in Node. What it makes
//! of free-form dates is tested further in the core's achievements/gog_tests.rs and the UI's lib/format_tests.rs.

use chrono::{
    DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc,
};

use crate::js_date::{date_parse_ms, js_date_parse, local_to_utc_in};

#[test]
fn reads_what_to_iso_string_writes_and_what_only_looks_like_it() {
    for (text, expected) in [
        ("2026-10-01T12:00:00.000Z", Some(1_790_856_000_000)),
        ("2026-10-01T12:00:00.123Z", Some(1_790_856_000_123)),
        ("1970-01-01T00:00:00.000Z", Some(0)),
        ("0000-01-01T00:00:00.000Z", Some(-62_167_219_200_000)),
        // A day past the month's end and the end of a day run on.
        ("2026-02-31T12:00:00.000Z", Some(1_772_539_200_000)),
        ("2026-10-01T24:00:00.000Z", Some(1_790_899_200_000)),
        ("2026-10-01T23:59:60.000Z", None),
        ("2026-13-01T12:00:00.000Z", None),
        ("2026-00-01T12:00:00.000Z", None),
        ("2026-10-01T12:00:00,000Z", None),
        ("2026-10-01T12:00:00.+00Z", None),
        ("2026-10-01T12:00:00.0éZ", None),
    ] {
        assert_eq!(date_parse_ms(text), expected, "{text}");
    }
}

#[test]
fn reads_the_other_spellings_of_a_date() {
    for (text, expected) in [
        ("2026-11-24 12:00:00Z", Some(1_795_521_600_000)),
        ("Tue, 24 Nov 2026 12:00:00 GMT", Some(1_795_521_600_000)),
        ("Oct 1, 2026 12:00 UTC", Some(1_790_856_000_000)),
        ("2026-11-31", Some(1_796_083_200_000)),
        ("2011-4-18T", None),
        ("a while ago", None),
        ("", None),
    ] {
        assert_eq!(date_parse_ms(text), expected, "{text}");
        assert_eq!(js_date_parse(text).is_some(), expected.is_some(), "{text}");
    }
}

/// New York in 2026: the clock goes from 02:00 to 03:00 on March 8 and from 02:00 back to 01:00 on November 1.
#[derive(Clone, Copy, Debug)]
struct NewYork;

fn hours_west(hours: i32) -> FixedOffset {
    FixedOffset::west_opt(hours * 3600).expect("an offset")
}

fn at(month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, month, day)
        .and_then(|date| date.and_hms_opt(hour, minute, 0))
        .expect("a time")
}

impl TimeZone for NewYork {
    type Offset = FixedOffset;

    fn from_offset(_offset: &FixedOffset) -> Self {
        NewYork
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
        self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).expect("noon"))
    }

    /// As chrono answers for the PC's zone off Windows: a repeated time's later instant first, and 02:00 as repeated.
    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
        let (standard, summer) = (hours_west(5), hours_west(4));
        if *local < at(3, 8, 2, 0) || *local > at(11, 1, 2, 0) {
            LocalResult::Single(standard)
        } else if *local < at(3, 8, 3, 0) {
            LocalResult::None
        } else if *local < at(11, 1, 1, 0) {
            LocalResult::Single(summer)
        } else {
            LocalResult::Ambiguous(standard, summer)
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
        self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).expect("noon"))
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
        let summer = *utc >= at(3, 8, 7, 0) && *utc < at(11, 1, 6, 0);
        hours_west(if summer { 4 } else { 5 })
    }
}

#[test]
fn reads_a_local_time_the_clock_skips_or_repeats_as_javascript_does() {
    for (local, expected) in [
        (at(3, 8, 1, 59), "2026-03-08T06:59:00.000Z"),
        // Skipped: read with the offset from before the switch, so 02:30 is 03:30.
        (at(3, 8, 2, 0), "2026-03-08T07:00:00.000Z"),
        (at(3, 8, 2, 30), "2026-03-08T07:30:00.000Z"),
        (at(3, 8, 3, 0), "2026-03-08T07:00:00.000Z"),
        // Repeated: the first of the two.
        (at(11, 1, 0, 59), "2026-11-01T04:59:00.000Z"),
        (at(11, 1, 1, 0), "2026-11-01T05:00:00.000Z"),
        (at(11, 1, 1, 30), "2026-11-01T05:30:00.000Z"),
        (at(11, 1, 2, 0), "2026-11-01T07:00:00.000Z"),
    ] {
        let utc: Option<DateTime<Utc>> = local_to_utc_in(&NewYork, &local);
        assert_eq!(
            utc.map(|utc| utc.to_rfc3339_opts(SecondsFormat::Millis, true))
                .as_deref(),
            Some(expected),
            "{local}"
        );
    }
}
