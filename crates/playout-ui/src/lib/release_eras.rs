//! Filters > Release: the ranges of years games are filtered by, and reading a game's release date. The port of
//! lib/releaseEras.ts.

use std::borrow::Borrow;
use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{Duration, NaiveDate, NaiveTime};
use playout_shared::translate_vars;
use playout_shared::types::Game;
use regex::Regex;

use crate::i18n::tv;

/// One choice of Filters > Release: the years it covers, `from` included, `to` excluded ("1990-2000" is 1990 to
/// 1999, and 2000 is in "2000-2005"); "2025-Present" has no end and "Before 1990" no start.
///
/// The label is [`ReleaseEra::label`]: two of them are words, read in the language shown (a getter in the TypeScript).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReleaseEra {
    pub id: &'static str,
    label: EraLabel,
    pub from: f64,
    pub to: f64,
}

/// How a [`ReleaseEra`] is labelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EraLabel {
    /// Numbers only ("2020-2025"), the same in every language.
    Years(&'static str),
    /// A translated text with a `{year}` in it: its key and the year.
    Text(&'static str, i64),
}

impl ReleaseEra {
    const fn years(id: &'static str, label: &'static str, from: f64, to: f64) -> Self {
        Self {
            id,
            label: EraLabel::Years(label),
            from,
            to,
        }
    }

    /// The name shown, in the language shown.
    pub fn label(&self) -> String {
        match self.label {
            EraLabel::Years(years) => years.to_string(),
            EraLabel::Text(key, year) => tv(key, translate_vars! { "year" => year }),
        }
    }
}

const BEFORE_1990: &str = "y-before-1990";

/// Filters > Release's choices, newest first (the sub-menu's order, under "All Dates").
pub const RELEASE_ERAS: &[ReleaseEra] = &[
    ReleaseEra {
        id: "y-2025",
        label: EraLabel::Text("lib.eras.present", 2025),
        from: 2025.0,
        to: f64::INFINITY,
    },
    ReleaseEra::years("y-2020-2025", "2020-2025", 2020.0, 2025.0),
    ReleaseEra::years("y-2015-2020", "2015-2020", 2015.0, 2020.0),
    ReleaseEra::years("y-2010-2015", "2010-2015", 2010.0, 2015.0),
    ReleaseEra::years("y-2005-2010", "2005-2010", 2005.0, 2010.0),
    ReleaseEra::years("y-2000-2005", "2000-2005", 2000.0, 2005.0),
    ReleaseEra::years("y-1990-2000", "1990-2000", 1990.0, 2000.0),
    ReleaseEra {
        id: BEFORE_1990,
        label: EraLabel::Text("lib.eras.before", 1990),
        from: f64::NEG_INFINITY,
        to: 1990.0,
    },
];

/// Choices saved before 0.1.128 that "Before 1990" took over (a tab picking one now picks it).
const OLD_ERAS: &[(&str, &str)] = &[("y-1950-1980", BEFORE_1990), ("y-1980-1990", BEFORE_1990)];

/// Saved Filters > Release choices with the old ones replaced (and each choice once).
pub fn current_era_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = OLD_ERAS
            .iter()
            .find(|(old, _)| old == id)
            .map_or(id.as_str(), |(_, new)| *new);
        if !out.iter().any(|known| known == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// The label of a Filters > Release choice.
pub fn release_era_label(id: &str) -> String {
    RELEASE_ERAS
        .iter()
        .find(|e| e.id == id)
        .map_or_else(|| id.to_string(), ReleaseEra::label)
}

/// "2020-09-17", "2020-09" or "2020" at the start of a release date.
static RELEASE_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]{4})(?:-([0-9]{2}))?(?:-([0-9]{2}))?").expect("static regex")
});

/// The year a game came out (its metadata's release date, "2020-09-17" or "2020"); `None` when unknown.
pub fn release_year(game: &Game) -> Option<i64> {
    let date = game.metadata.release_date.as_deref()?;
    let year: i64 = RELEASE_DATE.captures(date)?[1].parse().ok()?;
    (year > 0).then_some(year)
}

/// When a game came out, as a time for sorting (ms): its release date ("2020-09-17", "2020-09" or "2020"; a year
/// alone or a month alone counts as its first day). `None` when unknown.
pub fn release_time(game: &Game) -> Option<i64> {
    let found = RELEASE_DATE.captures(game.metadata.release_date.as_deref()?)?;
    let year: i32 = found[1].parse().ok()?;
    if year <= 0 {
        return None;
    }
    let part = |group: usize, last: u32| -> u32 {
        found
            .get(group)
            .and_then(|part| part.as_str().parse::<u32>().ok())
            .map_or(1, |part| part.clamp(1, last))
    };
    // Days past the month's end run on into the next one, as JavaScript's dates do ("2020-02-31" is 2 March).
    let month = NaiveDate::from_ymd_opt(year, part(2, 12), 1)?;
    let day = month.checked_add_signed(Duration::days(i64::from(part(3, 31)) - 1))?;
    Some(day.and_time(NaiveTime::MIN).and_utc().timestamp_millis())
}

/// The RELEASE_ERAS id of a year; `None` for an unknown year.
pub fn release_era_of(year: Option<i64>) -> Option<&'static str> {
    let year = year? as f64;
    RELEASE_ERAS
        .iter()
        .find(|e| year >= e.from && year < e.to)
        .map(|e| e.id)
}

/// The Filters > Release choices that have games in `games` (an era with none is not offered), and always "Before
/// 1990" at the bottom once any game's year is known.
pub fn library_release_eras<G: Borrow<Game>>(games: &[G]) -> Vec<ReleaseEra> {
    let mut present: HashSet<&str> = games
        .iter()
        .filter_map(|game| release_era_of(release_year(game.borrow())))
        .collect();
    if !present.is_empty() {
        present.insert(BEFORE_1990);
    }
    RELEASE_ERAS
        .iter()
        .filter(|e| present.contains(e.id))
        .copied()
        .collect()
}
