//! `Date.parse`, as V8 has it: the one reader of dates for every crate (helpers of the port: no TypeScript counterpart).
//!
//! This file needs nothing but chrono: playout-relay, which does not depend on this crate, includes it by its path.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// The characters `String.prototype.trim` removes (WhiteSpace and LineTerminator).
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{D}'
            | ' '
            | '\u{A0}'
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

/// `Date.parse` / `new Date(text)`: ISO 8601 (a date alone is UTC, a date and time without a zone is local time), then
/// every other spelling V8 reads ("2023-10-01 12:00:00Z", "Oct 1, 2026"). `None` is JavaScript's NaN. The text is not
/// trimmed first, as in V8: "2026-10-01 " is that day in local time, not in UTC.
// PORT-NOTE: V8's own parser (src/date/dateparser) written out, so that no text is a date here and none there.
pub fn js_date_parse(s: &str) -> Option<DateTime<Utc>> {
    iso_instant(s).or_else(|| v8_date::parse(s))
}

/// `Date.parse` in milliseconds since the epoch.
pub fn date_parse_ms(s: &str) -> Option<i64> {
    js_date_parse(s).map(|at| at.timestamp_millis())
}

/// `new Date(year, month, day, ...)`: a time on this PC's clock as an instant. One that came twice is the first of the
/// two, and one the clock skipped is read with the offset from before the change.
pub fn local_instant(naive: &NaiveDateTime) -> Option<DateTime<Utc>> {
    v8_date::local_to_utc(&Local, naive)
}

/// The form `toISOString` writes ("2026-10-01T12:00:00.000Z"), which nearly every date PlayOut reads has: a sort
/// compares thousands of them. `None` for any other text, and for one the full parser has to judge.
fn iso_instant(s: &str) -> Option<DateTime<Utc>> {
    let bytes = s.as_bytes();
    let marks = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
        (23, b'Z'),
    ];
    if bytes.len() != 24 || marks.iter().any(|(at, mark)| bytes[*at] != *mark) {
        return None;
    }
    let number = |from: usize, to: usize| {
        bytes[from..to].iter().try_fold(0_u32, |n, digit| {
            digit
                .is_ascii_digit()
                .then(|| n * 10 + u32::from(*digit - b'0'))
        })
    };
    let naive: NaiveDateTime =
        NaiveDate::from_ymd_opt(number(0, 4)? as i32, number(5, 7)?, number(8, 10)?)?
            .and_hms_milli_opt(
                number(11, 13)?,
                number(14, 16)?,
                number(17, 19)?,
                number(20, 23)?,
            )?;
    Some(Utc.from_utc_datetime(&naive))
}

/// [`local_instant`] in the zone a test gives.
#[cfg(test)]
pub(crate) fn local_to_utc_in<Tz: TimeZone>(
    zone: &Tz,
    naive: &NaiveDateTime,
) -> Option<DateTime<Utc>> {
    v8_date::local_to_utc(zone, naive)
}

mod v8_date {
    use std::ops::RangeInclusive;

    use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};

    use super::is_js_space;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Token {
        /// The value of the first nine significant digits, and how many digits were written.
        Number {
            n: i64,
            len: usize,
        },
        /// One of `:` `-` `+` `.` `)`.
        Symbol(char),
        Month(i64),
        AmPm(i64),
        /// A zone's name, with its hours from UTC.
        Zone(i64),
        /// The zone "Z".
        Zulu,
        /// The "T" between a date and a time.
        TimeSeparator,
        Word,
        WhiteSpace,
        Unknown,
        End,
    }

    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];

    /// A word by its first three characters; only a month's name may be longer than that.
    fn keyword(prefix: &str, len: usize) -> Token {
        if let Some(index) = MONTHS.iter().position(|month| *month == prefix) {
            return Token::Month(index as i64 + 1);
        }
        if len > 3 {
            return Token::Word;
        }
        match prefix {
            "am" => Token::AmPm(0),
            "pm" => Token::AmPm(12),
            "ut" | "utc" | "gmt" => Token::Zone(0),
            "z" => Token::Zulu,
            "edt" => Token::Zone(-4),
            "est" | "cdt" => Token::Zone(-5),
            "cst" | "mdt" => Token::Zone(-6),
            "mst" | "pdt" => Token::Zone(-7),
            "pst" => Token::Zone(-8),
            "t" => Token::TimeSeparator,
            _ => Token::Word,
        }
    }

    fn tokens(text: &str) -> Vec<Token> {
        // V8's reader takes a NUL for the end of the text.
        let chars: Vec<char> = text.chars().take_while(|c| *c != '\0').collect();
        let in_word = |c: char| c >= 'A' && !is_js_space(c);
        let mut out = Vec::new();
        let mut at = 0;
        while at < chars.len() {
            let start = at;
            let c = chars[at];
            if c.is_ascii_digit() {
                while chars.get(at) == Some(&'0') {
                    at += 1;
                }
                let mut n: i64 = 0;
                let mut significant = 0;
                while let Some(digit) = chars.get(at).and_then(|c| c.to_digit(10)) {
                    if significant < 9 {
                        n = n * 10 + i64::from(digit);
                    }
                    significant += 1;
                    at += 1;
                }
                out.push(Token::Number { n, len: at - start });
            } else if matches!(c, ':' | '-' | '+' | '.' | ')') {
                at += 1;
                out.push(Token::Symbol(c));
            } else if in_word(c) {
                while chars.get(at).is_some_and(|c| in_word(*c)) {
                    at += 1;
                }
                let prefix: String = chars[start..at]
                    .iter()
                    .take(3)
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                out.push(keyword(&prefix, at - start));
            } else if is_js_space(c) {
                at += 1;
                out.push(Token::WhiteSpace);
            } else if c == '(' {
                // A comment, up to its closing parenthesis (or the end).
                let mut depth = 0;
                loop {
                    match chars.get(at) {
                        Some('(') => depth += 1,
                        Some(')') => depth -= 1,
                        Some(_) => {}
                        None => break,
                    }
                    at += 1;
                    if depth == 0 {
                        break;
                    }
                }
                out.push(Token::Unknown);
            } else {
                at += 1;
                out.push(Token::Unknown);
            }
        }
        out
    }

    struct Scanner {
        tokens: Vec<Token>,
        at: usize,
    }

    impl Scanner {
        fn peek(&self) -> Token {
            self.tokens.get(self.at).copied().unwrap_or(Token::End)
        }

        fn advance(&mut self) -> Token {
            let token = self.peek();
            self.at += 1;
            token
        }

        fn skip(&mut self, symbol: char) -> bool {
            let found = self.peek() == Token::Symbol(symbol);
            if found {
                self.at += 1;
            }
            found
        }

        /// The next number, when it is written with exactly `digits` digits and lies in `range`.
        fn take_fixed(&mut self, digits: usize, range: RangeInclusive<i64>) -> Option<i64> {
            match self.peek() {
                Token::Number { n, len } if len == digits && range.contains(&n) => {
                    self.at += 1;
                    Some(n)
                }
                _ => None,
            }
        }
    }

    /// The first three digits of a second's fraction.
    fn milliseconds(n: i64, len: usize) -> i64 {
        match len {
            1 => n * 100,
            2 => n * 10,
            _ => n / 10_i64.pow(len.min(9) as u32 - 3),
        }
    }

    #[derive(Default)]
    struct Parts {
        day: Vec<i64>,
        named_month: Option<i64>,
        iso: bool,
        time: Vec<i64>,
        hour_offset: Option<i64>,
        zone_sign: Option<i64>,
        zone_hour: Option<i64>,
        zone_minute: Option<i64>,
    }

    impl Parts {
        fn add_day(&mut self, n: i64) -> Option<()> {
            (self.day.len() < 3).then(|| self.day.push(n))
        }

        fn add_time(&mut self, n: i64) -> Option<()> {
            (self.time.len() < 4).then(|| self.time.push(n))
        }

        fn end_time(&mut self) {
            self.time.resize(4, 0);
        }

        /// Whether `n` can be the next part of a time that was begun.
        fn expects_time(&self, n: i64) -> bool {
            match self.time.len() {
                1 | 2 => (0..=59).contains(&n),
                3 => (0..=999).contains(&n),
                _ => false,
            }
        }

        /// Whether `n` can be the minutes of an offset whose hours were read ("+02:00").
        fn expects_zone_minute(&self, n: i64) -> bool {
            self.zone_hour.is_some() && self.zone_minute.is_none() && (0..=59).contains(&n)
        }

        fn set_zone(&mut self, hours: i64) {
            self.zone_sign = Some(if hours < 0 { -1 } else { 1 });
            self.zone_hour = Some(hours.abs());
            self.zone_minute = Some(0);
        }

        fn is_utc(&self) -> bool {
            self.zone_hour == Some(0) && self.zone_minute == Some(0)
        }

        /// Year, month and day, once everything was read.
        fn date(&self) -> Option<(i64, i64, i64)> {
            let first = *self.day.first()?;
            let second = self.day.get(1).copied().unwrap_or(1);
            let third = self.day.get(2).copied().unwrap_or(1);
            let is_day = |n: i64| (1..=31).contains(&n);
            let (mut year, month, day) = match self.named_month {
                None if self.iso || !is_day(first) => (first, second, third),
                None => (third, first, second),
                Some(month) if !is_day(first) => (first, month, second),
                Some(month) => (second, month, first),
            };
            if !self.iso {
                if (0..=49).contains(&year) {
                    year += 2000;
                } else if (50..=99).contains(&year) {
                    year += 1900;
                }
            }
            ((1..=12).contains(&month) && is_day(day)).then_some((year, month, day))
        }

        /// The time of day in milliseconds.
        fn time_of_day(&self) -> Option<i64> {
            let part = |i: usize| self.time.get(i).copied().unwrap_or(0);
            let (mut hour, minute, second, ms) = (part(0), part(1), part(2), part(3));
            if let Some(offset) = self.hour_offset {
                if !(0..=12).contains(&hour) {
                    return None;
                }
                hour = hour % 12 + offset;
            }
            let in_day = (0..=23).contains(&hour)
                && (0..=59).contains(&minute)
                && (0..=59).contains(&second)
                && (0..=999).contains(&ms);
            // 24:00 is the end of the day.
            if !in_day && (hour != 24 || minute > 0 || second > 0 || ms > 0) {
                return None;
            }
            Some(((hour * 60 + minute) * 60 + second) * 1000 + ms)
        }
    }

    /// The ISO 8601 form. Gives the token the free-form reading goes on from (`End`: all was read), `None` when the
    /// text can be no date at all (it has the "T" of ISO 8601, and then something else).
    fn parse_iso(scan: &mut Scanner, parts: &mut Parts) -> Option<Token> {
        if let Token::Symbol(sign @ ('+' | '-')) = scan.peek() {
            let sign_token = scan.advance();
            let Some(year) = scan.take_fixed(6, 0..=999_999) else {
                return Some(sign_token);
            };
            if sign == '-' && year == 0 {
                return Some(sign_token);
            }
            parts.add_day(if sign == '-' { -year } else { year })?;
        } else if let Some(year) = scan.take_fixed(4, 0..=9999) {
            parts.add_day(year)?;
        } else {
            return Some(scan.advance());
        }
        if scan.skip('-') {
            let Some(month) = scan.take_fixed(2, 1..=12) else {
                return Some(scan.advance());
            };
            parts.add_day(month)?;
            if scan.skip('-') {
                let Some(day) = scan.take_fixed(2, 1..=31) else {
                    return Some(scan.advance());
                };
                parts.add_day(day)?;
            }
        }
        if scan.peek() != Token::TimeSeparator {
            if scan.peek() != Token::End {
                return Some(scan.advance());
            }
        } else {
            scan.advance();
            let hour = scan.take_fixed(2, 0..=24)?;
            parts.add_time(hour)?;
            // 24:00 is allowed, but no other time that begins with 24.
            let last = if hour == 24 { 0 } else { 59 };
            if !scan.skip(':') {
                return None;
            }
            parts.add_time(scan.take_fixed(2, 0..=last)?)?;
            if scan.skip(':') {
                parts.add_time(scan.take_fixed(2, 0..=last)?)?;
                if scan.skip('.') {
                    match scan.advance() {
                        Token::Number { n, len } if hour != 24 || n == 0 => {
                            parts.add_time(milliseconds(n, len))?;
                        }
                        _ => return None,
                    }
                }
            }
            if scan.peek() == Token::Zulu {
                scan.advance();
                parts.set_zone(0);
            } else if let Token::Symbol(sign @ ('+' | '-')) = scan.peek() {
                scan.advance();
                parts.zone_sign = Some(if sign == '-' { -1 } else { 1 });
                if let Some(hhmm) = scan.take_fixed(4, 0..=2359) {
                    if hhmm % 100 > 59 {
                        return None;
                    }
                    parts.zone_hour = Some(hhmm / 100);
                    parts.zone_minute = Some(hhmm % 100);
                } else {
                    parts.zone_hour = Some(scan.take_fixed(2, 0..=23)?);
                    if !scan.skip(':') {
                        return None;
                    }
                    parts.zone_minute = Some(scan.take_fixed(2, 0..=59)?);
                }
            }
            if scan.peek() != Token::End {
                return None;
            }
        }
        if parts.zone_hour.is_none() && parts.time.is_empty() {
            parts.set_zone(0);
        }
        parts.iso = true;
        Some(Token::End)
    }

    pub(super) fn parse(text: &str) -> Option<DateTime<Utc>> {
        let mut scan = Scanner {
            tokens: tokens(text),
            at: 0,
        };
        let mut parts = Parts::default();
        let mut token = parse_iso(&mut scan, &mut parts)?;
        let mut has_number = !parts.day.is_empty();
        while token != Token::End {
            match token {
                Token::Number { n, .. } => {
                    has_number = true;
                    if scan.skip(':') {
                        if scan.skip(':') {
                            // "12::" is 12:00.
                            if !parts.time.is_empty() {
                                return None;
                            }
                            parts.add_time(n)?;
                            parts.add_time(0)?;
                        } else {
                            parts.add_time(n)?;
                            scan.skip('.');
                        }
                    } else if scan.skip('.') && parts.expects_time(n) {
                        parts.add_time(n)?;
                        let Token::Number { n, len } = scan.advance() else {
                            return None;
                        };
                        // A fraction after the milliseconds has no place, and is left out.
                        let _ = parts.add_time(milliseconds(n, len));
                        parts.end_time();
                    } else if parts.expects_zone_minute(n) {
                        parts.zone_minute = Some(n);
                    } else if parts.expects_time(n) {
                        parts.add_time(n)?;
                        parts.end_time();
                        if !matches!(
                            scan.peek(),
                            Token::End | Token::WhiteSpace | Token::Zulu | Token::Symbol('+' | '-')
                        ) {
                            return None;
                        }
                    } else {
                        parts.add_day(n)?;
                        scan.skip('-');
                    }
                }
                Token::AmPm(offset) if !parts.time.is_empty() => {
                    parts.hour_offset = Some(offset);
                }
                Token::Month(month) => {
                    parts.named_month = Some(month);
                    scan.skip('-');
                }
                Token::Zone(hours) if has_number => parts.set_zone(hours),
                Token::Zulu if has_number => parts.set_zone(0),
                Token::AmPm(_)
                | Token::Zone(_)
                | Token::Zulu
                | Token::TimeSeparator
                | Token::Word => {
                    // Other words may only come before the first number, and not right before it.
                    if has_number || matches!(scan.peek(), Token::Number { .. }) {
                        return None;
                    }
                }
                Token::Symbol(sign @ ('+' | '-')) if parts.is_utc() || !parts.time.is_empty() => {
                    parts.zone_sign = Some(if sign == '-' { -1 } else { 1 });
                    // The number may be missing.
                    let (mut n, mut len) = (0, 0);
                    if let Token::Number {
                        n: value,
                        len: digits,
                    } = scan.peek()
                    {
                        scan.advance();
                        (n, len) = (value, digits);
                    }
                    has_number = true;
                    if scan.peek() == Token::Symbol(':') {
                        parts.zone_hour = Some(n);
                        parts.zone_minute = None;
                    } else {
                        let (hour, minute) = match len {
                            // "GMT-8".
                            1 | 2 => (n, 0),
                            3 | 4 => (n / 100, n % 100),
                            _ => return None,
                        };
                        parts.zone_hour = Some(hour);
                        parts.zone_minute = Some(minute);
                    }
                }
                Token::Symbol('+' | '-' | ')') if has_number => return None,
                _ => {}
            }
            token = scan.advance();
        }

        let (year, month, day) = parts.date()?;
        let time = parts.time_of_day()?;
        // A day past the month's end runs on into the next one (February 31 is March 3).
        let naive = NaiveDate::from_ymd_opt(year as i32, month as u32, 1)?
            .and_hms_opt(0, 0, 0)?
            .checked_add_signed(Duration::days(day - 1))?
            .checked_add_signed(Duration::milliseconds(time))?;
        let Some(sign) = parts.zone_sign else {
            return local_to_utc(&Local, &naive);
        };
        // V8 counts in 32 bits here.
        let seconds =
            (parts.zone_hour.unwrap_or(0) * 3600 + parts.zone_minute.unwrap_or(0) * 60) as u32;
        let seconds = i64::from(i32::try_from(seconds).ok()?);
        let utc = naive.checked_sub_signed(Duration::seconds(sign * seconds))?;
        Some(Utc.from_utc_datetime(&utc))
    }

    /// A time on this PC's clock: the first of the two when the clock was put back over it, and with the offset from
    /// before when it was put forward over it (02:30 is then 03:30), as in JavaScript. `zone` is the PC's.
    // PORT-NOTE: chrono's own `from_local_datetime` is not asked: off Windows it gives the two instants of a repeated
    // time in the wrong order, and it takes the end of the repeated hour (02:00) for a repeated time as well.
    pub(super) fn local_to_utc<Tz: TimeZone>(
        zone: &Tz,
        naive: &NaiveDateTime,
    ) -> Option<DateTime<Utc>> {
        let offset_at = |utc: &NaiveDateTime| zone.offset_from_utc_datetime(utc).fix();
        // No zone is a day from UTC: these are the offsets before and after any change near that time.
        let before = offset_at(&naive.checked_sub_signed(Duration::days(1))?);
        let after = offset_at(&naive.checked_add_signed(Duration::days(1))?);
        let mut utc = naive.checked_sub_offset(before)?;
        if offset_at(&utc) != before {
            let later = naive.checked_sub_offset(after)?;
            if offset_at(&later) == after {
                utc = later;
            }
        }
        Some(Utc.from_utc_datetime(&utc))
    }
}
