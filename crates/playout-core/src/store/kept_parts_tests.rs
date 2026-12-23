// Port-only: what a typed record cannot hold is kept beside it (kept_parts.rs).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::kept_parts::KeptRecords;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Inner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inner: Option<Inner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<Inner>,
}

const OPEN: &[&[&str]] = &[&["open"]];

/// The records read from `saved`, and what is kept of them.
fn read(saved: Value) -> (IndexMap<String, Record>, KeptRecords) {
    let mut kept = KeptRecords::default();
    let mut records = IndexMap::new();
    for (key, value) in saved.as_object().expect("records") {
        match Record::deserialize(value) {
            Ok(record) => {
                kept.note(key, value, &record, OPEN);
                records.insert(key.clone(), record);
            }
            Err(_) => kept.keep_unread(key.clone(), value.clone()),
        }
    }
    (records, kept)
}

fn written(records: &IndexMap<String, Record>, kept: &KeptRecords) -> Value {
    serde_json::to_value(kept.with(records)).expect("the records as JSON")
}

fn saved() -> Value {
    json!({
        "one": {
            "name": "One",
            "inner": { "a": 1, "b": 2 },
            "open": { "a": 1, "b": 2 },
            "more": null,
            "list": [1, { "x": 1.0 }]
        },
        "odd": { "title": "no name" },
        "text": "no record",
        "plain": { "name": "Plain", "inner": { "a": 5 } }
    })
}

#[test]
fn unchanged_records_are_written_as_they_were() {
    let saved = saved();
    let (records, kept) = read(saved.clone());
    assert_eq!(records.len(), 2);
    assert_eq!(kept.keys().collect::<Vec<_>>(), ["one"]);
    assert_eq!(written(&records, &kept), saved);
}

#[test]
fn a_changed_field_is_written_as_it_is_now() {
    let (mut records, kept) = read(saved());
    let one = records.get_mut("one").expect("the record");
    one.inner = Some(Inner { a: Some(3) });
    one.open = Some(Inner { a: Some(3) });
    let now = written(&records, &kept);
    // A record without a place for unknown fields is one value: the new one replaces it whole.
    assert_eq!(now["one"]["inner"], json!({ "a": 3 }));
    // One that has it is looked into: only `a` changed.
    assert_eq!(now["one"]["open"], json!({ "a": 3, "b": 2 }));
    assert_eq!(now["one"]["list"], json!([1, { "x": 1.0 }]));
    // A record that went takes its unknown fields along.
    let one = records.get_mut("one").expect("the record");
    one.open = None;
    assert_eq!(written(&records, &kept)["one"].get("open"), None);
}

#[test]
fn forgets_and_moves_with_the_record() {
    let (mut records, mut kept) = read(saved());
    kept.forget_field("one", "list");
    assert_eq!(written(&records, &kept)["one"].get("list"), None);
    let one = records.shift_remove("one").expect("the record");
    records.insert("two".to_string(), one);
    kept.move_to("one", "two");
    kept.forget_missing(&records);
    assert_eq!(
        written(&records, &kept)["two"]["inner"],
        json!({ "a": 1, "b": 2 })
    );
    kept.forget("two");
    assert_eq!(written(&records, &kept)["two"]["inner"], json!({ "a": 1 }));
    // An entry that did not read stays until a record takes its key.
    let plain = records["plain"].clone();
    records.insert("odd".to_string(), plain);
    let now = written(&records, &kept);
    assert_eq!(now["odd"]["name"], "Plain");
    assert_eq!(now["text"], "no record");
}
