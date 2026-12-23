use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Local, NaiveDate, SecondsFormat, Utc};
use playout_shared::difficulty::EffectiveDifficulty;
use playout_shared::types::{Game, LibrarySortId};
use serde_json::{json, Value};

use crate::i18n::set_language;
use crate::lib::library_sections::{
    downloading_rail, library_sections, not_installed_rail, playable_rail, rail_entries,
    section_index_at, LibrarySection, RailEntry, SectionGroup, OTHER_SCRIPTS,
};
use crate::lib::library_view::{sort_library, DownloadRanks};
use crate::lib::reviews::ReviewValue;

const TITLE: LibrarySortId = LibrarySortId::TitleAsc;
const RECENT: LibrarySortId = LibrarySortId::Recent;

/// The TS `game(id, patch)`: a Steam game with `patch`'s fields laid over it.
fn game(id: &str, patch: Value) -> Game {
    let title = patch.get("title").and_then(Value::as_str).unwrap_or(id);
    let lower = title.to_lowercase();
    let mut base = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": lower.strip_prefix("the ").unwrap_or(&lower),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn titled(title: &str) -> Game {
    game(title, json!({ "title": title }))
}

/// `new Date(year, month - 1, day, hour)`: a local time.
fn local(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(hour, 0, 0))
        .and_then(|at| at.and_local_timezone(Local).earliest())
        .expect("a local time")
        .with_timezone(&Utc)
}

/// Tuesday 3 Nov 2026, 15:00 local.
fn now() -> DateTime<Utc> {
    local(2026, 11, 3, 15)
}

/// `date.toISOString()`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// An ISO timestamp `days` local days before now(), at `hour` local.
fn days_ago_at(days: i64, hour: u32) -> String {
    let date = NaiveDate::from_ymd_opt(2026, 11, 3).expect("a date") - Duration::days(days);
    iso(date
        .and_hms_opt(hour, 0, 0)
        .and_then(|at| at.and_local_timezone(Local).earliest())
        .expect("a local time")
        .with_timezone(&Utc))
}

fn days_ago(days: i64) -> String {
    days_ago_at(days, 12)
}

fn played(id: &str, last_played: &str) -> Game {
    game(id, json!({ "lastPlayed": last_played }))
}

fn added(id: &str, added_at: &str) -> Game {
    game(id, json!({ "addedAt": added_at }))
}

/// `sortLibrary(games, sort, reversed)`.
fn sorted(games: &[Game], sort: LibrarySortId, reversed: bool) -> Vec<Game> {
    sort_library(
        games, sort, reversed, None, None, false, None, None, None, None, None,
    )
}

/// `sortLibrary` in playable-first order, with the games being downloaded.
fn playable_sorted(
    games: &[Game],
    sort: LibrarySortId,
    reversed: bool,
    downloading: Option<&DownloadRanks>,
) -> Vec<Game> {
    sort_library(
        games,
        sort,
        reversed,
        None,
        None,
        true,
        None,
        None,
        None,
        None,
        downloading,
    )
}

/// `librarySections(games, sort, NOW)`.
fn sections_of(games: &[Game], sort: LibrarySortId) -> Vec<LibrarySection> {
    library_sections(
        games,
        sort,
        Some(now()),
        None,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
}

/// `librarySections` of a playable-first list, with the games being downloaded.
fn playable_sections(
    games: &[Game],
    sort: LibrarySortId,
    downloading: Option<&DownloadRanks>,
) -> Vec<LibrarySection> {
    library_sections(
        games,
        sort,
        Some(now()),
        None,
        None,
        true,
        None,
        None,
        None,
        None,
        downloading,
    )
}

fn labels(sections: &[LibrarySection]) -> Vec<&str> {
    sections.iter().map(|s| s.label.as_str()).collect()
}

fn shorts(sections: &[LibrarySection]) -> Vec<&str> {
    sections.iter().map(|s| s.short.as_str()).collect()
}

fn sizes(sections: &[LibrarySection]) -> Vec<usize> {
    sections.iter().map(|s| s.size).collect()
}

fn groups(sections: &[LibrarySection]) -> Vec<Option<&'static str>> {
    sections
        .iter()
        .map(|s| s.group.map(|group| group.as_str()))
        .collect()
}

fn label_short_size(sections: &[LibrarySection]) -> Vec<(&str, &str, usize)> {
    sections
        .iter()
        .map(|s| (s.label.as_str(), s.short.as_str(), s.size))
        .collect()
}

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

fn entry(label: &str, target: Option<usize>) -> RailEntry {
    RailEntry {
        label: label.to_string(),
        target,
    }
}

/// The entry labelled `label`.
fn find<'a>(entries: &'a [RailEntry], label: &str) -> &'a RailEntry {
    entries
        .iter()
        .find(|e| e.label == label)
        .expect("the entry")
}

fn covers(sections: &[LibrarySection], length: usize) {
    let mut next = 0;
    for section in sections {
        assert_eq!(section.start, next);
        assert!(section.size > 0);
        next += section.size;
    }
    assert_eq!(next, length);
    let keys: HashSet<&str> = sections.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys.len(), sections.len());
}

// librarySections

#[test]
fn sections_the_release_date_sort_by_year_games_without_a_date_last() {
    let dated = |id: &str, date: &str| game(id, json!({ "metadata": { "releaseDate": date } }));
    let games = sorted(
        &[
            dated("a", "2024-06-13"),
            dated("b", "2024-01-02"),
            dated("c", "1998"),
            game("d", json!({})),
        ],
        LibrarySortId::Release,
        false,
    );
    let sections = sections_of(&games, LibrarySortId::Release);
    assert_eq!(labels(&sections), ["2024", "1998", "Unknown date"]);
    assert_eq!(sizes(&sections), [2, 1, 1]);
}

#[test]
fn returns_nothing_for_an_empty_library() {
    assert!(sections_of(&[], TITLE).is_empty());
    assert!(sections_of(&[], RECENT).is_empty());
}

#[test]
fn buckets_title_sorts_by_first_letter_digits_and_symbols_under_hash() {
    let with_title = |id: &str, title: &str| game(id, json!({ "title": title }));
    let games = sorted(
        &[
            with_title("a1", "Alan Wake"),
            with_title("a2", "Abzu"),
            with_title("b", "Braid"),
            with_title("n", "1080 Snowboarding"),
            with_title("s", "!Symbol"),
            with_title("the", "The Witcher"),
            with_title("z", "Zelda"),
        ],
        TITLE,
        false,
    );
    let sections = sections_of(&games, TITLE);
    assert_eq!(labels(&sections), ["#", "A", "B", "W", "Z"]);
    assert_eq!(sizes(&sections), [2, 2, 1, 1, 1]);
    assert_eq!((sections[0].short.as_str(), sections[0].start), ("#", 0));
    covers(&sections, games.len());

    let desc = sorted(&games, TITLE, true);
    let desc_sections = sections_of(&desc, TITLE);
    assert_eq!(labels(&desc_sections), ["Z", "W", "B", "A", "#"]);
    covers(&desc_sections, desc.len());
}

#[test]
fn strips_accents_and_puts_an_empty_title_under_hash() {
    let games = sorted(
        &[
            game("e1", json!({ "title": "Éclair" })),
            game("e2", json!({ "title": "Elden Ring" })),
            game("o", json!({ "title": "Ōkami" })),
            game("empty", json!({ "title": "", "sortTitle": "" })),
        ],
        TITLE,
        false,
    );
    let sections = sections_of(&games, TITLE);
    assert_eq!(labels(&sections), ["#", "E", "O"]);
    assert_eq!(sections[1].size, 2);
}

#[test]
fn uses_the_user_title_override_when_there_is_no_sort_title() {
    let games = [game(
        "x",
        json!({ "title": "Zork", "sortTitle": "", "user": { "titleOverride": "Adventure" } }),
    )];
    assert_eq!(labels(&sections_of(&games, TITLE)), ["A"]);
}

#[test]
fn buckets_recent_by_local_day_of_last_played_never_played_last() {
    let games = sorted(
        &[
            played("t1", &days_ago_at(0, 14)),
            played("t2", &days_ago_at(0, 0)),
            played("y", &days_ago_at(1, 23)),
            played("d3", &days_ago(3)),
            played("jan", &iso(local(2026, 1, 5, 10))),
            played("old", &iso(local(2024, 11, 3, 10))),
            game("never1", json!({})),
            played("never2", "not a date"),
        ],
        RECENT,
        false,
    );
    let sections = sections_of(&games, RECENT);
    assert_eq!(
        label_short_size(&sections),
        [
            ("Today", "Today", 2),
            ("Yesterday", "Yday", 1),
            ("31 Oct", "31 Oct", 1),
            ("5 Jan", "5 Jan", 1),
            ("3 Nov 2024", "Nov 24", 1),
            ("Never played", "Never", 2),
        ]
    );
    covers(&sections, games.len());
}

/// `labels(librarySections(games, 'recent', now))`, `None`: without the argument.
fn recent_labels_at(games: &[Game], now: Option<DateTime<Utc>>) -> Vec<String> {
    library_sections(
        games, RECENT, now, None, None, false, None, None, None, None, None,
    )
    .into_iter()
    .map(|s| s.label)
    .collect()
}

#[test]
fn treats_yesterday_across_a_month_boundary() {
    let games = [played("y", &iso(local(2026, 11, 30, 22)))];
    assert_eq!(
        recent_labels_at(&games, Some(local(2026, 12, 1, 9))),
        ["Yesterday"]
    );
}

#[test]
fn defaults_now_to_the_current_date() {
    let at = DateTime::from_timestamp_millis(crate::rt::date_now()).expect("a time");
    let games = [played("t", &iso(at))];
    assert_eq!(recent_labels_at(&games, None), ["Today"]);
}

#[test]
fn buckets_added_by_day_of_added_at_a_missing_one_under_unknown() {
    let games = sorted(
        &[
            added("a", &days_ago(0)),
            added("b", &days_ago(10)),
            added("c", ""),
        ],
        LibrarySortId::Added,
        false,
    );
    let sections = sections_of(&games, LibrarySortId::Added);
    assert_eq!(labels(&sections), ["Today", "24 Oct", "Unknown"]);
    assert_eq!(shorts(&sections), ["Today", "24 Oct", "?"]);
}

#[test]
fn buckets_older_added_dates_by_month_this_year_and_by_year_before_that() {
    // A store's own dates (Steam's "Date Added to Library") reach back years: not one section a day.
    let games = sorted(
        &[
            added("a", &days_ago(29)),
            added("b", &iso(local(2026, 9, 20, 12))),
            added("c", &iso(local(2026, 9, 2, 12))),
            added("d", &iso(local(2026, 1, 5, 12))),
            added("e", &iso(local(2025, 12, 30, 12))),
            added("f", &iso(local(2025, 3, 1, 12))),
            added("g", &iso(local(2011, 4, 27, 12))),
        ],
        LibrarySortId::Added,
        false,
    );
    let sections = sections_of(&games, LibrarySortId::Added);
    assert_eq!(
        label_short_size(&sections),
        [
            ("5 Oct", "5 Oct", 1),
            ("Sep", "Sep", 2),
            ("Jan", "Jan", 1),
            ("2025", "2025", 2),
            ("2011", "2011", 1),
        ]
    );
    covers(&sections, games.len());
}

#[test]
fn sections_each_part_of_a_playable_first_list_by_the_sort_playable_part_first() {
    let not_installed =
        |id: &str, last: &str| game(id, json!({ "installed": false, "lastPlayed": last }));
    let games = playable_sorted(
        &[
            played("i1", &days_ago(0)),
            played("i2", &days_ago(1)),
            game("i3", json!({})),
            not_installed("u1", &days_ago(0)),
            not_installed("u2", &days_ago(40)),
            game("u3", json!({ "installed": false })),
        ],
        RECENT,
        false,
        None,
    );
    let sections = playable_sections(&games, RECENT, None);
    let shown: Vec<_> = sections
        .iter()
        .map(|s| (s.label.as_str(), s.size, s.group))
        .collect();
    let playable = Some(SectionGroup::Playable);
    let rest = Some(SectionGroup::NotInstalled);
    assert_eq!(
        shown,
        [
            ("Today", 1, playable),
            ("Yesterday", 1, playable),
            ("Never played", 1, playable),
            ("Today", 1, rest),
            ("24 Sep", 1, rest),
            ("Never played", 1, rest),
        ]
    );
    assert_eq!(sections[3].key, format!("uninstalled/{}", sections[0].key));
    covers(&sections, games.len());
    // Off: plain sections, no group.
    assert!(sections_of(&games, RECENT)
        .iter()
        .all(|s| s.group.is_none()));
}

#[test]
fn splits_title_letters_per_part_keeping_keys_unique() {
    let games = playable_sorted(
        &[
            game("a-in", json!({ "title": "Alpha" })),
            game("b-out", json!({ "title": "Beta", "installed": false })),
            game("a-out", json!({ "title": "Abzu", "installed": false })),
            game("z-in", json!({ "title": "Zed" })),
        ],
        TITLE,
        false,
        None,
    );
    assert_eq!(ids(&games), ["a-in", "z-in", "a-out", "b-out"]);
    let sections = playable_sections(&games, TITLE, None);
    let shown: Vec<_> = sections
        .iter()
        .map(|s| (s.label.as_str(), s.start, s.group))
        .collect();
    assert_eq!(
        shown,
        [
            ("A", 0, Some(SectionGroup::Playable)),
            ("Z", 1, Some(SectionGroup::Playable)),
            ("A", 2, Some(SectionGroup::NotInstalled)),
            ("B", 3, Some(SectionGroup::NotInstalled)),
        ]
    );
    covers(&sections, games.len());
}

#[test]
fn has_only_one_part_when_every_game_is_or_none_is_playable() {
    let installed = [titled("Alpha"), titled("Beta")];
    assert_eq!(
        groups(&playable_sections(&installed, TITLE, None)),
        [Some("playable"), Some("playable")]
    );
    let none = installed.map(|g| Game {
        installed: false,
        ..g
    });
    let sections = playable_sections(&none, TITLE, None);
    assert_eq!(
        groups(&sections),
        [Some("not-installed"), Some("not-installed")]
    );
    // No boundary entry on the rail with one part.
    assert_eq!(rail_entries(&sections, TITLE, None, false, None).len(), 27);
}

#[test]
fn buckets_most_played_by_total_playtime_bands() {
    let h = 60;
    let minutes = |id: &str, own: i64, store: Option<i64>| {
        let mut patch = json!({ "playtimeMinutes": own });
        if let Some(store) = store {
            patch["storePlaytimeMinutes"] = json!(store);
        }
        game(id, patch)
    };
    let games = sorted(
        &[
            minutes("a", 150 * h, None),
            minutes("b", 40 * h, Some(20 * h)),
            minutes("c", 0, Some(20 * h)),
            minutes("d", 10 * h, None),
            minutes("e", 5 * h, None),
            minutes("f", 59, None),
            minutes("g", h, None),
            game("z", json!({})),
        ],
        LibrarySortId::MostPlayed,
        false,
    );
    assert_eq!(
        label_short_size(&sections_of(&games, LibrarySortId::MostPlayed)),
        [
            ("100+ h", "100h+", 1),
            ("50–100 h", "50h", 1),
            ("20–50 h", "20h", 1),
            ("10–20 h", "10h", 1),
            ("5–10 h", "5h", 1),
            ("1–5 h", "1h", 1),
            ("Under 1 h", "<1h", 1),
            ("Not played", "0h", 1),
        ]
    );
}

#[test]
fn keeps_runs_contiguous_when_the_input_is_not_sorted() {
    let games = ["Alpha", "Beta", "Another", "Avalon"].map(titled);
    let sections = sections_of(&games, TITLE);
    let shown: Vec<_> = sections
        .iter()
        .map(|s| (s.label.as_str(), s.start, s.size))
        .collect();
    assert_eq!(shown, [("A", 0, 1), ("B", 1, 1), ("A", 2, 2)]);
    assert_eq!(sections[2].key, "letter:A~2");
    covers(&sections, games.len());
}

// sectionIndexAt

fn six_titles() -> Vec<LibrarySection> {
    let games = ["Alpha", "Apex", "Beta", "Cobalt", "Crow", "Cat"].map(titled);
    sections_of(&sorted(&games, TITLE, false), TITLE)
}

#[test]
fn finds_the_section_containing_an_index() {
    let sections = six_titles();
    let found: Vec<_> = (0..6).map(|i| section_index_at(&sections, i)).collect();
    assert_eq!(found, [0, 0, 1, 2, 2, 2].map(Some));
}

#[test]
fn clamps_out_of_range_indexes_and_returns_none_without_sections() {
    // PORT-NOTE: an index below 0 (the original's -3) cannot be passed; one before the first section's start can.
    let sections = six_titles();
    assert_eq!(section_index_at(&sections[1..], 0), Some(0));
    assert_eq!(section_index_at(&sections, 99), Some(2));
    assert_eq!(section_index_at(&[], 0), None);
}

#[test]
fn works_with_a_single_section() {
    assert_eq!(
        section_index_at(&sections_of(&[titled("A")], TITLE), 0),
        Some(0)
    );
}

// railEntries

fn four_titles(reversed: bool) -> Vec<Game> {
    sorted(&["42", "Alpha", "Beta", "Zed"].map(titled), TITLE, reversed)
}

#[test]
fn lists_hash_then_a_to_z_for_title_asc_missing_letters_none() {
    let entries = rail_entries(
        &sections_of(&four_titles(false), TITLE),
        TITLE,
        None,
        false,
        None,
    );
    assert_eq!(entries.len(), 27);
    assert_eq!(entries[0], entry("#", Some(0)));
    assert_eq!(entries[1], entry("A", Some(1)));
    assert_eq!(entries[2], entry("B", Some(2)));
    assert_eq!(entries[3], entry("C", None));
    assert_eq!(entries[26], entry("Z", Some(3)));
}

#[test]
fn lists_z_to_a_then_hash_for_a_reversed_title_sort() {
    let desc = four_titles(true);
    let titles: Vec<&str> = desc.iter().map(|g| g.title.as_str()).collect();
    assert_eq!(titles, ["Zed", "Beta", "Alpha", "42"]);
    let entries = rail_entries(&sections_of(&desc, TITLE), TITLE, Some(27), true, None);
    assert_eq!(entries.len(), 27);
    let shown: String = entries.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(shown, "ZYXWVUTSRQPONMLKJIHGFEDCBA#");
    assert_eq!(entries[0], entry("Z", Some(0)));
    assert_eq!(entries[1], entry("Y", None));
    assert_eq!(entries[24], entry("B", Some(1)));
    assert_eq!(entries[25], entry("A", Some(2)));
    assert_eq!(entries[26], entry("#", Some(3)));
}

#[test]
fn ignores_reversed_for_sorts_other_than_title() {
    let recent = sorted(
        &[played("a", &days_ago(0)), played("b", &days_ago(1))],
        RECENT,
        true,
    );
    assert_eq!(
        rail_entries(&sections_of(&recent, RECENT), RECENT, Some(27), true, None),
        [entry("Yday", Some(0)), entry("Today", Some(1))]
    );
}

#[test]
fn shows_every_title_letter_without_a_target_for_an_empty_library() {
    let entries = rail_entries(&[], TITLE, None, false, None);
    assert_eq!(entries.len(), 27);
    assert!(entries.iter().all(|e| e.target.is_none()));
}

#[test]
fn lists_short_labels_and_starts_for_other_sorts() {
    let recent = sorted(
        &[
            played("a", &days_ago(0)),
            played("b", &days_ago(1)),
            game("c", json!({})),
        ],
        RECENT,
        false,
    );
    assert_eq!(
        rail_entries(&sections_of(&recent, RECENT), RECENT, None, false, None),
        [
            entry("Today", Some(0)),
            entry("Yday", Some(1)),
            entry("Never", Some(2)),
        ]
    );
}

fn targets(entries: &[RailEntry]) -> Vec<usize> {
    entries
        .iter()
        .map(|e| e.target.expect("a target"))
        .collect()
}

#[test]
fn down_samples_a_long_day_list_to_max_keeping_first_and_last() {
    let games: Vec<Game> = (0..100)
        .map(|i| played(&format!("g{i}"), &days_ago(i)))
        .collect();
    let sections = sections_of(&sorted(&games, RECENT, false), RECENT);
    assert_eq!(sections.len(), 100);
    let entries = rail_entries(&sections, RECENT, Some(10), false, None);
    assert_eq!(entries.len(), 10);
    assert_eq!(entries[0], entry("Today", Some(0)));
    assert_eq!(entries[9].target, Some(99));
    // In order, each once.
    assert!(targets(&entries).windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(rail_entries(&sections, RECENT, None, false, None).len(), 27);
    assert_eq!(
        rail_entries(&sections, RECENT, Some(1), false, None),
        [entry("Today", Some(0))]
    );
    assert!(rail_entries(&sections, RECENT, Some(0), false, None).is_empty());
}

// railEntries with playable first

fn two_parts(reversed: bool) -> Vec<Game> {
    playable_sorted(
        &[
            game("alpha", json!({ "title": "Alpha" })),
            game("zed", json!({ "title": "Zed" })),
            game("abzu", json!({ "title": "Abzu", "installed": false })),
            game("beta", json!({ "title": "Beta", "installed": false })),
        ],
        TITLE,
        reversed,
        None,
    )
}

#[test]
fn jumps_to_letters_of_the_part_in_view_else_the_other_part_then_to_the_other_part() {
    let sections = playable_sections(&two_parts(false), TITLE, None);
    // In the playable part (section 0): A is Alpha (0), B only exists below (Beta, 3).
    let top = rail_entries(&sections, TITLE, None, false, Some(0));
    assert_eq!(top.len(), 28);
    assert_eq!(find(&top, "A").target, Some(0));
    assert_eq!(find(&top, "B").target, Some(3));
    assert_eq!(find(&top, "Z").target, Some(1));
    assert_eq!(top.last(), Some(&entry(&not_installed_rail(), Some(2))));
    // Scrolled into the not-installed part (section 2): A is Abzu (2), Z only exists above.
    let below = rail_entries(&sections, TITLE, None, false, Some(2));
    assert_eq!(find(&below, "A").target, Some(2));
    assert_eq!(find(&below, "Z").target, Some(1));
    assert_eq!(below.last(), Some(&entry(&playable_rail(), Some(0))));
}

#[test]
fn keeps_the_reversed_letter_order_and_the_jump_entry_last() {
    let desc = two_parts(true);
    assert_eq!(ids(&desc), ["zed", "alpha", "beta", "abzu"]);
    let rail = rail_entries(
        &playable_sections(&desc, TITLE, None),
        TITLE,
        None,
        true,
        Some(0),
    );
    assert_eq!(rail[0], entry("Z", Some(0)));
    assert_eq!(rail[rail.len() - 2], entry("#", None));
    assert_eq!(rail[rail.len() - 1], entry(&not_installed_rail(), Some(2)));
}

#[test]
fn labels_the_first_not_installed_section_on_other_sorts_and_always_keeps_it() {
    let recent = playable_sorted(
        &[
            played("i1", &days_ago(0)),
            played("i2", &days_ago(1)),
            game(
                "u1",
                json!({ "installed": false, "lastPlayed": days_ago(0) }),
            ),
            game("u2", json!({ "installed": false })),
        ],
        RECENT,
        false,
        None,
    );
    assert_eq!(
        rail_entries(
            &playable_sections(&recent, RECENT, None),
            RECENT,
            None,
            false,
            None
        ),
        [
            entry("Today", Some(0)),
            entry("Yday", Some(1)),
            entry(&not_installed_rail(), Some(2)),
            entry("Never", Some(3)),
        ]
    );
    let many: Vec<Game> = (0..100)
        .map(|i| {
            game(
                &format!("g{i}"),
                json!({ "lastPlayed": days_ago(i), "installed": i % 4 == 0 }),
            )
        })
        .collect();
    let sections = playable_sections(&playable_sorted(&many, RECENT, false, None), RECENT, None);
    let entries = rail_entries(&sections, RECENT, Some(10), false, None);
    assert_eq!(entries.len(), 10);
    let boundary = sections
        .iter()
        .find(|s| s.group == Some(SectionGroup::NotInstalled))
        .expect("the not-installed part");
    assert!(entries.contains(&entry(&not_installed_rail(), Some(boundary.start))));
    assert_eq!(entries[0].target, Some(0));
    assert_eq!(
        entries.last().and_then(|e| e.target),
        sections.last().map(|s| s.start)
    );
    assert!(targets(&entries).windows(2).all(|pair| pair[0] <= pair[1]));
}

// title sections follow the sort collation

#[test]
fn gives_every_letter_one_contiguous_section_whatever_the_script() {
    let titles = [
        "2048",
        "aether",
        "ætherborn",
        "afar",
        "øresund",
        "oz",
        "zelda",
        "þórr",
        "ƒable",
        "окко",
    ];
    let games = titles.map(titled);
    for reversed in [false, true] {
        let sections = sections_of(&sorted(&games, TITLE, reversed), TITLE);
        let distinct: HashSet<&str> = labels(&sections).into_iter().collect();
        assert_eq!(distinct.len(), sections.len(), "{:?}", labels(&sections));
        assert!(sections.iter().all(|s| !s.key.contains('~')));
    }
    let asc = sections_of(&sorted(&games, TITLE, false), TITLE);
    assert_eq!(asc[0].label, "#");
    let rail = rail_entries(&asc, TITLE, None, false, None);
    assert_eq!(rail[0], entry("#", Some(0)));
    assert_eq!(rail.last().map(|e| e.label.as_str()), Some("…"));
}

#[test]
fn puts_accented_and_joined_letters_with_their_base_letter() {
    let one = |title: &str| labels(&sections_of(&[titled(title)], TITLE))[0].to_string();
    assert_eq!(one("Žižka"), "Z");
    assert_eq!(one("Ætherborn"), "A");
    assert_eq!(one("Øresund"), "O");
    assert_eq!(one("Ñandú"), "N");
    assert_eq!(one("Окко"), OTHER_SCRIPTS);
}

// reversed title rail with other scripts

#[test]
fn puts_the_other_scripts_entry_first_and_hash_last() {
    let games = ["2048", "alpha", "zelda", "\u{043e}\u{043a}\u{043a}\u{043e}"].map(titled);
    let sections = sections_of(&sorted(&games, TITLE, true), TITLE);
    let rail = rail_entries(&sections, TITLE, None, true, None);
    assert_eq!(rail.len(), 28);
    assert_eq!(rail[0], entry(OTHER_SCRIPTS, Some(0)));
    assert_eq!(rail[1], entry("Z", Some(1)));
    assert_eq!(rail[26], entry("A", Some(2)));
    assert_eq!(rail[27], entry("#", Some(3)));
}

// size sections

fn sized_games() -> Vec<Game> {
    let gb = 1024f64.powi(3);
    let sized = |id: &str, size: Option<f64>| {
        let user = match size {
            Some(size) => json!({ "installSize": (size * gb) as i64 }),
            None => json!({}),
        };
        game(id, json!({ "installed": false, "user": user }))
    };
    vec![
        sized("huge", Some(150.0)),
        sized("hundred", Some(100.0)),
        sized("ninety", Some(99.9)),
        sized("forty", Some(40.0)),
        sized("twenty", Some(20.0)),
        sized("ten", Some(10.0)),
        sized("two", Some(2.0)),
        sized("one", Some(1.0)),
        sized("tiny", Some(0.5)),
        sized("unknown-a", None),
        sized("unknown-b", None),
    ]
}

#[test]
fn buckets_the_size_sort_by_size_band_unknown_sizes_last() {
    let games = sized_games();
    let sorted = sorted(&games, LibrarySortId::Size, false);
    assert_eq!(ids(&sorted), ids(&games));
    let sections = sections_of(&sorted, LibrarySortId::Size);
    assert_eq!(
        labels(&sections),
        [
            "100+ GB",
            "60-99 GB",
            "30-60 GB",
            "15-30 GB",
            "5-15 GB",
            "1-5 GB",
            "0-1 GB",
            "Unknown size",
        ]
    );
    assert_eq!(sizes(&sections), [2, 1, 1, 1, 1, 2, 1, 2]);
    let last = &sections[7];
    assert_eq!(
        (last.key.as_str(), last.short.as_str(), last.start),
        ("size:unknown", "?", 9)
    );
    covers(&sections, sorted.len());
}

#[test]
fn keeps_unknown_size_last_when_reversed() {
    let sorted = sorted(&sized_games(), LibrarySortId::Size, true);
    let sections = sections_of(&sorted, LibrarySortId::Size);
    assert_eq!(
        labels(&sections),
        [
            "0-1 GB",
            "1-5 GB",
            "5-15 GB",
            "15-30 GB",
            "30-60 GB",
            "60-99 GB",
            "100+ GB",
            "Unknown size",
        ]
    );
    covers(&sections, sorted.len());
    let rail = rail_entries(&sections, LibrarySortId::Size, Some(27), true, None);
    let shown: Vec<&str> = rail.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(shown, shorts(&sections));
}

// active players sections

fn counted_games() -> Vec<Game> {
    let counted = |id: &str, count: Option<i64>| {
        let metadata = match count {
            Some(count) => json!({
                "currentPlayers": { "count": count, "updatedAt": "2026-11-03T12:00:00.000Z" }
            }),
            None => json!({}),
        };
        game(id, json!({ "metadata": metadata }))
    };
    vec![
        counted("huge", Some(800_000)),
        counted("big", Some(100_000)),
        counted("large", Some(25_000)),
        counted("mid", Some(1_000)),
        counted("small", Some(450)),
        counted("tiny", Some(99)),
        counted("one", Some(1)),
        counted("empty", Some(0)),
        counted("unknown-a", None),
        counted("unknown-b", None),
    ]
}

#[test]
fn buckets_the_active_players_sort_by_player_band_unknown_counts_last() {
    let games = counted_games();
    let sorted = sorted(&games, LibrarySortId::Players, false);
    assert_eq!(ids(&sorted), ids(&games));
    let sections = sections_of(&sorted, LibrarySortId::Players);
    assert_eq!(
        labels(&sections),
        [
            "100K+ players",
            "10K–100K",
            "1K–10K",
            "100–1K",
            "Under 100",
            "No one playing",
            "Unknown",
        ]
    );
    assert_eq!(sizes(&sections), [2, 1, 1, 1, 2, 1, 2]);
    assert_eq!(
        shorts(&sections),
        ["100K+", "10K", "1K", "100", "<100", "0", "?"]
    );
    assert_eq!(
        (sections[6].key.as_str(), sections[6].start),
        ("players:unknown", 8)
    );
    covers(&sections, sorted.len());
}

#[test]
fn keeps_unknown_last_when_reversed() {
    let sorted = sorted(&counted_games(), LibrarySortId::Players, true);
    let sections = sections_of(&sorted, LibrarySortId::Players);
    assert_eq!(
        labels(&sections),
        [
            "No one playing",
            "Under 100",
            "100–1K",
            "1K–10K",
            "10K–100K",
            "100K+ players",
            "Unknown",
        ]
    );
    covers(&sections, sorted.len());
    let rail = rail_entries(&sections, LibrarySortId::Players, Some(27), true, None);
    let shown: Vec<&str> = rail.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(shown, shorts(&sections));
}

// H.L.T.B. sort sections

fn timed_games() -> Vec<Game> {
    let timed = |title: &str, hltb: Value| {
        game(
            &title.to_lowercase(),
            json!({ "title": title, "metadata": { "hltb": hltb } }),
        )
    };
    vec![
        timed("A", json!({ "main": 1.5 })),
        timed("B", json!({ "main": 2 })),
        timed("C", json!({ "main": 15 })),
        timed("D", json!({ "main": 150 })),
        game("e", json!({ "title": "E" })),
        timed("F", json!({ "missedAt": "2026-01-01T00:00:00.000Z" })),
    ]
}

#[test]
fn has_the_hltb_filters_bands_shortest_first_then_the_games_without_a_time() {
    let sorted = sorted(&timed_games(), LibrarySortId::Hltb, false);
    assert_eq!(ids(&sorted), ["a", "b", "c", "d", "e", "f"]);
    let sections = sections_of(&sorted, LibrarySortId::Hltb);
    assert_eq!(
        labels(&sections),
        ["0-3 Hours", "10-20 Hours", "100+ Hours", "No time yet"]
    );
    assert_eq!(shorts(&sections), ["0-3h", "10-20h", "100h+", "?"]);
    assert_eq!(sizes(&sections), [2, 1, 1, 2]);
    assert_eq!(
        (sections[3].key.as_str(), sections[3].start),
        ("hltb:none", 4)
    );
    covers(&sections, sorted.len());
}

#[test]
fn runs_longest_first_when_reversed_the_games_without_a_time_still_last() {
    let sorted = sorted(&timed_games(), LibrarySortId::Hltb, true);
    let sections = sections_of(&sorted, LibrarySortId::Hltb);
    assert_eq!(
        labels(&sections),
        ["100+ Hours", "10-20 Hours", "0-3 Hours", "No time yet"]
    );
    covers(&sections, sorted.len());
}

#[test]
fn names_the_hltb_sections_in_spanish() {
    set_language("es");
    let sections = sections_of(
        &sorted(&timed_games(), LibrarySortId::Hltb, false),
        LibrarySortId::Hltb,
    );
    set_language("en");
    assert_eq!(
        labels(&sections),
        [
            "0-3 horas",
            "10-20 horas",
            "100+ horas",
            "Sin tiempo todavía"
        ]
    );
}

#[test]
fn sections_by_the_time_it_is_given_another_copy_of_the_card() {
    let sections = library_sections(
        &[titled("A")],
        LibrarySortId::Hltb,
        Some(now()),
        None,
        None,
        false,
        None,
        None,
        None,
        Some(&|_: &Game| Some(45.0)),
        None,
    );
    assert_eq!(labels(&sections), ["20-50 Hours"]);
}

// Difficulty sort sections

fn tagged(id: &str, title: &str, tags: &[&str]) -> Game {
    game(
        id,
        json!({ "title": title, "metadata": { "steamTags": { "tags": tags } } }),
    )
}

fn levelled_games() -> Vec<Game> {
    let picked = |id: &str, title: &str, level: &str| {
        game(
            id,
            json!({ "title": title, "metadata": { "difficulty": level } }),
        )
    };
    vec![
        picked("cup", "Cup", "impossible"),
        tagged("souls", "Souls", &["Difficult"]),
        game("alpha", json!({ "title": "Alpha" })),
        game("bravo", json!({ "title": "Bravo" })),
        picked("easy", "Easy", "easy"),
        tagged("vn", "VN", &["Visual Novel"]),
    ]
}

#[test]
fn has_one_section_per_level_hardest_first_first_letter_on_the_rail() {
    let games = levelled_games();
    let sorted = sorted(&games, LibrarySortId::Difficulty, false);
    assert_eq!(ids(&sorted), ids(&games));
    let sections = sections_of(&sorted, LibrarySortId::Difficulty);
    assert_eq!(
        labels(&sections),
        ["Impossible", "Hard", "Medium", "Easy", "Story"]
    );
    assert_eq!(shorts(&sections), ["I", "H", "M", "E", "S"]);
    assert_eq!(sizes(&sections), [1, 1, 2, 1, 1]);
    assert_eq!(
        (sections[2].key.as_str(), sections[2].start),
        ("difficulty:medium", 2)
    );
    covers(&sections, sorted.len());
}

#[test]
fn runs_easiest_first_when_reversed() {
    let sorted = sorted(&levelled_games(), LibrarySortId::Difficulty, true);
    let sections = sections_of(&sorted, LibrarySortId::Difficulty);
    assert_eq!(
        labels(&sections),
        ["Story", "Easy", "Medium", "Hard", "Impossible"]
    );
    covers(&sections, sorted.len());
}

#[test]
fn names_the_levels_in_spanish() {
    set_language("es");
    let sections = sections_of(
        &sorted(&levelled_games(), LibrarySortId::Difficulty, false),
        LibrarySortId::Difficulty,
    );
    set_language("en");
    assert_eq!(
        labels(&sections),
        ["Imposible", "Difícil", "Media", "Fácil", "Historia"]
    );
    assert_eq!(shorts(&sections), ["I", "D", "M", "F", "H"]);
}

#[test]
fn puts_the_tools_games_in_a_last_section_of_their_own_both_ways() {
    // N/A (Tools): Steam tag Utilities.
    let mut with_tools = levelled_games();
    with_tools.push(tagged("wall", "Wallpaper", &["Utilities"]));
    with_tools.push(tagged("aaa", "AAA Tool", &["Utilities", "Casual"]));
    for reversed in [false, true] {
        let sorted = sorted(&with_tools, LibrarySortId::Difficulty, reversed);
        assert_eq!(ids(&sorted[sorted.len() - 2..]), ["aaa", "wall"]);
        let sections = sections_of(&sorted, LibrarySortId::Difficulty);
        assert_eq!(sections.len(), 6);
        assert_eq!(
            sections[5],
            LibrarySection {
                key: "difficulty:tools".to_string(),
                label: "N/A (Tools)".to_string(),
                short: "N/A".to_string(),
                start: 6,
                size: 2,
                group: None,
            }
        );
        covers(&sections, sorted.len());
    }
    set_language("es");
    let sections = sections_of(
        &sorted(&with_tools, LibrarySortId::Difficulty, false),
        LibrarySortId::Difficulty,
    );
    set_language("en");
    let last = sections.last().expect("a section");
    assert_eq!(
        (last.label.as_str(), last.short.as_str()),
        ("N/D (Herramientas)", "N/D")
    );
}

#[test]
fn sections_by_the_level_it_is_given_another_copy_of_the_card() {
    let of = |g: &Game| {
        if g.id == "a" {
            EffectiveDifficulty::Impossible
        } else {
            EffectiveDifficulty::Medium
        }
    };
    let sections = library_sections(
        &[game("a", json!({ "title": "A" }))],
        LibrarySortId::Difficulty,
        Some(now()),
        None,
        None,
        false,
        None,
        None,
        Some(&of),
        None,
        None,
    );
    assert_eq!(labels(&sections), ["Impossible"]);
}

// active players of a card with copies

#[test]
fn sorts_and_sections_by_the_count_it_is_given_another_copy_of_the_card() {
    let games = [
        game("a", json!({ "title": "A" })),
        game("b", json!({ "title": "B" })),
    ];
    let counts = HashMap::from([("b", 20_000)]);
    let players_of = |g: &Game| counts.get(g.id.as_str()).copied();
    let sort = |reversed: bool| {
        sort_library(
            &games,
            LibrarySortId::Players,
            reversed,
            None,
            None,
            false,
            Some(&players_of),
            None,
            None,
            None,
            None,
        )
    };
    assert_eq!(ids(&sort(false)), ["b", "a"]);
    assert_eq!(ids(&sort(true)), ["b", "a"]);
    let sections = library_sections(
        &sort(false),
        LibrarySortId::Players,
        Some(now()),
        None,
        None,
        false,
        Some(&players_of),
        None,
        None,
        None,
        None,
    );
    assert_eq!(labels(&sections), ["10K–100K", "Unknown"]);
}

// Reviews sort sections

fn scored(id: &str, score: Option<i64>) -> Game {
    let metadata = match score {
        Some(score) => json!({ "reviewScore": { "source": "steam", "score": score } }),
        None => json!({}),
    };
    game(id, json!({ "metadata": metadata }))
}

fn scored_games() -> Vec<Game> {
    vec![
        scored("perfect", Some(100)),
        scored("great", Some(96)),
        scored("ninety", Some(90)),
        scored("eighty-seven", Some(87)),
        scored("eighty", Some(80)),
        scored("seventy-six", Some(76)),
        scored("seventy", Some(70)),
        scored("sixty", Some(65)),
        scored("fifty", Some(50)),
        scored("ten", Some(10)),
        scored("none-a", None),
        scored("none-b", None),
    ]
}

#[test]
fn buckets_the_reviews_sort_by_filters_reviews_band_no_score_last() {
    let games = scored_games();
    let sorted = sorted(&games, LibrarySortId::Reviews, false);
    assert_eq!(ids(&sorted), ids(&games));
    let sections = sections_of(&sorted, LibrarySortId::Reviews);
    assert_eq!(
        labels(&sections),
        [
            "95-100", "90-95", "85-90", "80-85", "75-80", "70-75", "60-70", "40-60", "0-40",
            "No score",
        ]
    );
    assert_eq!(sizes(&sections), [2, 1, 1, 1, 1, 1, 1, 1, 1, 2]);
    assert_eq!(
        shorts(&sections),
        ["95", "90", "85", "80", "75", "70", "60", "40", "0", "?"]
    );
    assert_eq!(
        (sections[9].key.as_str(), sections[9].start),
        ("reviews:none", 10)
    );
    covers(&sections, sorted.len());
}

#[test]
fn keeps_no_score_last_when_reversed() {
    let sorted = sorted(&scored_games(), LibrarySortId::Reviews, true);
    let sections = sections_of(&sorted, LibrarySortId::Reviews);
    assert_eq!(
        labels(&sections),
        [
            "0-40", "40-60", "60-70", "70-75", "75-80", "80-85", "85-90", "90-95", "95-100",
            "No score",
        ]
    );
    covers(&sections, sorted.len());
}

#[test]
fn sections_by_the_score_it_is_given_another_copy_of_the_card() {
    let games = [scored("b", Some(55)), scored("a", None)];
    let reviews_of = |g: &Game| {
        (g.id == "a").then_some(ReviewValue {
            score: 91.0,
            count: 3,
        })
    };
    let sorted = sort_library(
        &games,
        LibrarySortId::Reviews,
        false,
        None,
        None,
        false,
        None,
        Some(&reviews_of),
        None,
        None,
        None,
    );
    assert_eq!(ids(&sorted), ["a", "b"]);
    // b's own score is not what the accessor gives: it has none here.
    let sections = library_sections(
        &sorted,
        LibrarySortId::Reviews,
        Some(now()),
        None,
        None,
        false,
        None,
        Some(&reviews_of),
        None,
        None,
        None,
    );
    assert_eq!(labels(&sections), ["90-95", "No score"]);
}

// the Downloads part of a playable-first list

fn download_games() -> Vec<Game> {
    let out = |id: &str, title: &str| game(id, json!({ "title": title, "installed": false }));
    vec![
        game("a-in", json!({ "title": "Alpha" })),
        game("z-in", json!({ "title": "Zed" })),
        out("a-out", "Abzu"),
        out("b-out", "Beta"),
        out("z-dl", "Zork"),
        out("c-dl", "Celeste"),
    ]
}

fn ranks() -> DownloadRanks {
    [("z-dl".to_string(), 0), ("c-dl".to_string(), 1)]
        .into_iter()
        .collect()
}

#[test]
fn is_one_downloads_section_the_playable_and_not_installed_parts_after_it() {
    let ranks = ranks();
    let games = playable_sorted(&download_games(), TITLE, false, Some(&ranks));
    assert_eq!(
        ids(&games),
        ["z-dl", "c-dl", "a-in", "z-in", "a-out", "b-out"]
    );
    let sections = playable_sections(&games, TITLE, Some(&ranks));
    let shown: Vec<_> = sections
        .iter()
        .map(|s| {
            (
                s.key.as_str(),
                s.label.as_str(),
                s.start,
                s.size,
                s.group.map_or("", |group| group.as_str()),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("downloading/", "Downloads", 0, 2, "downloading"),
            ("letter:A", "A", 2, 1, "playable"),
            ("letter:Z", "Z", 3, 1, "playable"),
            ("uninstalled/letter:A", "A", 4, 1, "not-installed"),
            ("uninstalled/letter:B", "B", 5, 1, "not-installed"),
        ]
    );
    assert_eq!(sections[0].short, downloading_rail());
    covers(&sections, games.len());
    assert!(!sections.iter().any(|s| s.key.contains('~')));
}

#[test]
fn starts_the_title_rail_with_dl_letters_skipping_the_downloads_play_jumping_to_the_playable_part()
{
    let ranks = ranks();
    let games = playable_sorted(&download_games(), TITLE, false, Some(&ranks));
    let sections = playable_sections(&games, TITLE, Some(&ranks));
    let top = rail_entries(&sections, TITLE, None, false, Some(0));
    assert_eq!(top[0], entry(&downloading_rail(), Some(0)));
    // Z is the playable Zed (3), not the downloading Zork (0); C (Celeste downloads) has no letter.
    assert_eq!(find(&top, "Z").target, Some(3));
    assert_eq!(find(&top, "C").target, None);
    assert_eq!(top.last(), Some(&entry(&not_installed_rail(), Some(4))));
    let below = rail_entries(&sections, TITLE, None, false, Some(3));
    assert_eq!(below.last(), Some(&entry(&playable_rail(), Some(2))));
    assert_eq!(find(&below, "A").target, Some(4));
}

#[test]
fn keeps_dl_first_on_other_sorts_also_when_down_sampled() {
    let ranks = ranks();
    let mut all = download_games();
    all.extend((0..12).map(|i| played(&format!("p{i}"), &days_ago(i))));
    let games = playable_sorted(&all, RECENT, false, Some(&ranks));
    let sections = playable_sections(&games, RECENT, Some(&ranks));
    assert_eq!(sections[0].group, Some(SectionGroup::Downloading));
    let entries = rail_entries(&sections, RECENT, Some(6), false, None);
    assert_eq!(entries[0], entry(&downloading_rail(), Some(0)));
    assert_eq!(entries.len(), 6);
    assert!(entries.iter().any(|e| e.label == not_installed_rail()));
}

#[test]
fn makes_no_boundary_entry_when_only_downloads_and_not_installed_games_are_shown() {
    let ranks = ranks();
    let mut out = download_games();
    out.retain(|g| !g.installed);
    let games = playable_sorted(&out, TITLE, false, Some(&ranks));
    let sections = playable_sections(&games, TITLE, Some(&ranks));
    assert_eq!(
        groups(&sections),
        [
            Some("downloading"),
            Some("not-installed"),
            Some("not-installed")
        ]
    );
    let entries = rail_entries(&sections, TITLE, None, false, None);
    assert_eq!(entries[0].label, downloading_rail());
    assert_eq!(entries.len(), 28);
}

#[test]
fn changes_nothing_without_downloads() {
    // Android, an empty queue.
    let none = DownloadRanks::default();
    let games = playable_sorted(&download_games(), TITLE, false, Some(&none));
    assert_eq!(
        playable_sections(&games, TITLE, Some(&none)),
        playable_sections(&games, TITLE, None)
    );
}
