use chrono::{DateTime, TimeZone, Utc};

use super::seen::{is_new, read_seen, record_seen, write_seen, NEW_FOR_MS};

const T0: &str = "2026-11-01T00:00:00.000Z";
const T1: &str = "2026-11-10T00:00:00.000Z";

fn date(iso: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(iso)
        .expect("a test date")
        .with_timezone(&Utc)
}

#[test]
fn treats_everything_in_the_first_complete_check_as_already_listed() {
    let s = record_seen(None, ["a", "b"], T0);
    assert_eq!(s.baseline, T0);
    assert!(!is_new(Some(&s), "a", date(T1)));
}

#[test]
fn marks_ids_that_appear_in_a_later_check_as_new_for_two_weeks() {
    let first = record_seen(None, ["a"], T0);
    let s = record_seen(Some(&first), ["a", "c"], T1);
    assert_eq!(s.ids.get("a").map(String::as_str), Some(T0));
    assert!(is_new(Some(&s), "c", date(T1)));
    let later = Utc
        .timestamp_millis_opt(date(T1).timestamp_millis() + NEW_FOR_MS + 1)
        .single()
        .expect("a test date");
    assert!(!is_new(Some(&s), "c", later));
    assert!(!is_new(Some(&s), "unknown", date(T1)));
    assert!(!is_new(None, "c", date(T1)));
}

#[test]
fn keeps_ids_that_drop_out_of_a_catalog_they_are_not_new_when_they_come_back() {
    let first = record_seen(None, ["a", "b"], T0);
    let second = record_seen(Some(&first), ["a"], T1);
    let s = record_seen(Some(&second), ["a", "b"], T1);
    assert!(!is_new(Some(&s), "b", date(T1)));
}

#[tokio::test]
async fn round_trips_and_ignores_a_damaged_file() {
    let dir = tempfile::Builder::new()
        .prefix("seen-")
        .tempdir()
        .expect("a temp dir");
    let file = dir.path().join("sub").join("seen.json");
    assert_eq!(read_seen(&file).await, None);
    let s = record_seen(None, ["x"], T0);
    write_seen(&file, &s).await.expect("written");
    assert_eq!(read_seen(&file).await, Some(s));
    tokio::fs::write(&file, "{oops").await.expect("written");
    assert_eq!(read_seen(&file).await, None);
}
