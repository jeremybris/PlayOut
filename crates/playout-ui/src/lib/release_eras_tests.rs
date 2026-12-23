//! The port of releaseEras.test.ts.

use playout_shared::types::Game;
use serde_json::json;

use super::release_eras::{
    current_era_ids, library_release_eras, release_era_label, release_era_of, release_time,
    release_year, ReleaseEra, RELEASE_ERAS,
};

fn dated(release_date: Option<&str>) -> Game {
    let metadata = release_date.map_or_else(|| json!({}), |date| json!({ "releaseDate": date }));
    serde_json::from_value(json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": metadata,
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game")
}

fn game(release_date: &str) -> Game {
    dated(Some(release_date))
}

fn labels(eras: &[ReleaseEra]) -> Vec<String> {
    eras.iter().map(ReleaseEra::label).collect()
}

#[test]
fn offers_the_ranges_newest_first_ending_with_before_1990_so_no_year_is_left_out() {
    assert_eq!(
        labels(RELEASE_ERAS),
        [
            "2025-Present",
            "2020-2025",
            "2015-2020",
            "2010-2015",
            "2005-2010",
            "2000-2005",
            "1990-2000",
            "Before 1990"
        ]
    );
    // Back to back: each range ends where the one before it (newer) starts.
    for pair in RELEASE_ERAS.windows(2) {
        assert_eq!(pair[1].to, pair[0].from);
    }
}

#[test]
fn reads_tabs_saved_with_the_old_pre_1990_ranges_as_before_1990() {
    let saved = ["y-1950-1980", "y-1980-1990", "y-2025"].map(String::from);
    assert_eq!(current_era_ids(&saved), ["y-before-1990", "y-2025"]);
}

#[test]
fn puts_a_year_in_the_range_that_starts_with_it_never_in_two() {
    for (year, era) in [
        (1950, "y-before-1990"),
        (1979, "y-before-1990"),
        (1985, "y-before-1990"),
        (1989, "y-before-1990"),
        (1990, "y-1990-2000"),
        (1972, "y-before-1990"),
        (2000, "y-2000-2005"),
        (2007, "y-2005-2010"),
        (2024, "y-2020-2025"),
        (2025, "y-2025"),
        (2031, "y-2025"),
        // Before 1990 has no start: an early arcade or computer game (1949) is in it too.
        (1949, "y-before-1990"),
    ] {
        assert_eq!(release_era_of(Some(year)), Some(era), "{year}");
    }
    assert_eq!(release_era_of(None), None);
    assert_eq!(release_era_label("y-2025"), "2025-Present");
}

#[test]
fn reads_the_year_from_a_full_date_or_a_year_alone() {
    assert_eq!(release_year(&game("2020-09-17")), Some(2020));
    assert_eq!(release_year(&game("1998")), Some(1998));
    assert_eq!(release_year(&game("soon")), None);
    assert_eq!(release_year(&dated(None)), None);
}

#[test]
fn offers_only_the_ranges_some_game_was_released_in_newest_first() {
    let eras = library_release_eras(&[
        game("2020-09-17"),
        game("1998-03-31"),
        dated(None),
        game("2021"),
        game("1987"),
    ]);
    assert_eq!(labels(&eras), ["2020-2025", "1990-2000", "Before 1990"]);
    assert_eq!(library_release_eras(&[dated(None)]), []);
    // Before 1990 is always at the bottom once some year is known.
    assert_eq!(
        labels(&library_release_eras(&[game("2021")])),
        ["2020-2025", "Before 1990"]
    );
}

/// Added with the port: JavaScript's `Date` did the calendar work of `releaseTime`.
#[test]
fn reads_the_time_as_javascript_dates_do() {
    let time = |date: &str| release_time(&game(date));
    assert_eq!(time("1970-01-02"), Some(86_400_000));
    assert_eq!(time("2020-09-17"), Some(1_600_300_800_000));
    assert_eq!(time("2020"), time("2020-01-01"));
    assert_eq!(time("2020-09"), time("2020-09-01"));
    // Out of range: the nearest month, and a day that runs on into the next month.
    assert_eq!(time("2020-13-01"), time("2020-12-01"));
    assert_eq!(time("2020-00-00"), time("2020-01-01"));
    assert_eq!(time("2020-02-31"), time("2020-03-02"));
    // A year below 100 is that year, not 19xx.
    assert_eq!(time("0099"), Some(-59_042_995_200_000));
    assert_eq!(time("0000-05-05"), None);
    assert_eq!(time("soon"), None);
    assert_eq!(release_time(&dated(None)), None);
}
