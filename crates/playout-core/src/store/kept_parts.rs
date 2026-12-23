//! What a saved record holds that its type cannot: a field inside a record without a place for unknown ones, a value
//! this version does not know (a newer PlayOut's store id or enum value), a whole entry that does not read. It is
//! kept beside the typed records and written back with them, so a library opened by an older PlayOut loses nothing.
//!
//! PORT-NOTE: added for the Rust port. The TypeScript stores held the parsed JSON itself, so all of this survived a
//! load and a save without anyone looking at it. The records people and scans change most (Game, its metadata, media
//! and user data, PlaySession) carry their unknown fields themselves (`unknown`); this is for the rest.

use std::collections::HashMap;

use indexmap::IndexMap;
use serde::ser::{Error, SerializeMap};
use serde::{Serialize, Serializer};
use serde_json::Value;

/// One field of a record whose saved value the typed record does not hold as it was.
#[derive(Debug, Clone, PartialEq)]
struct KeptPart {
    /// Where it is, from the record down.
    path: Vec<String>,
    /// What the typed record has there instead (None: nothing).
    stand_in: Option<Value>,
    /// What was saved.
    saved: Value,
}

/// Whether two values say the same: `90.0` and `90` are one number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, x)| y.get(key).is_some_and(|y| same(x, y)))
        }
        _ => a == b,
    }
}

/// The parts of `saved` that `typed` does not hold as they were. Records named in `open` are looked into field by
/// field; any other field is one part, whole.
fn compare(
    saved: &Value,
    typed: &Value,
    open: &[&[&str]],
    path: &mut Vec<String>,
    parts: &mut Vec<KeptPart>,
) {
    if same(saved, typed) {
        return;
    }
    if let (Value::Object(saved), Value::Object(typed)) = (saved, typed) {
        let is_open = open.iter().any(|names| {
            names.len() == path.len() && names.iter().zip(path.iter()).all(|(a, b)| *a == b)
        });
        if path.is_empty() || is_open {
            for (key, value) in saved {
                path.push(key.clone());
                match typed.get(key) {
                    Some(typed) => compare(value, typed, open, path, parts),
                    None => parts.push(KeptPart {
                        path: path.clone(),
                        stand_in: None,
                        saved: value.clone(),
                    }),
                }
                path.pop();
            }
            return;
        }
    }
    // Nothing was saved there: the record's neutral value is as good.
    if saved.is_null() {
        return;
    }
    parts.push(KeptPart {
        path: path.clone(),
        stand_in: Some(typed.clone()),
        saved: saved.clone(),
    });
}

/// Put a kept part back into `record`, unless that field changed since it was read.
fn put_back(record: &mut Value, part: &KeptPart) {
    let Some((name, parents)) = part.path.split_last() else {
        return;
    };
    let mut fields = record.as_object_mut();
    for parent in parents {
        fields = fields
            .and_then(|fields| fields.get_mut(parent))
            .and_then(Value::as_object_mut);
    }
    let Some(fields) = fields else {
        return;
    };
    let unchanged = match (fields.get(name), &part.stand_in) {
        (None, None) => true,
        (Some(now), Some(stand_in)) => same(now, stand_in),
        _ => false,
    };
    if unchanged {
        fields.insert(name.clone(), part.saved.clone());
    }
}

/// What is kept of one map of records (the games, the platforms), by the records' keys.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct KeptRecords {
    parts: HashMap<String, Vec<KeptPart>>,
    /// The entries that do not read at all.
    unread: IndexMap<String, Value>,
}

impl KeptRecords {
    /// Compare a record as it was saved with what was read of it. `open`: the records inside it that keep their own
    /// unknown fields (so each field of theirs is a part of its own).
    pub(super) fn note<T: Serialize>(
        &mut self,
        key: &str,
        saved: &Value,
        record: &T,
        open: &[&[&str]],
    ) {
        let Ok(typed) = serde_json::to_value(record) else {
            return;
        };
        let mut parts = Vec::new();
        compare(saved, &typed, open, &mut Vec::new(), &mut parts);
        if !parts.is_empty() {
            self.parts.insert(key.to_string(), parts);
        }
    }

    /// Keep an entry that does not read.
    pub(super) fn keep_unread(&mut self, key: String, saved: Value) {
        self.unread.insert(key, saved);
    }

    /// The keys of the records of which something is kept.
    pub(super) fn keys(&self) -> impl Iterator<Item = &String> {
        self.parts.keys()
    }

    /// The record is gone, or another one took its place.
    pub(super) fn forget(&mut self, key: &str) {
        self.parts.remove(key);
    }

    /// Forget what is kept of `field` (and in it) of one record.
    pub(super) fn forget_field(&mut self, key: &str, field: &str) {
        if let Some(parts) = self.parts.get_mut(key) {
            parts.retain(|part| part.path.first().is_none_or(|name| name != field));
        }
    }

    /// Forget the records `records` no longer has.
    pub(super) fn forget_missing<T>(&mut self, records: &IndexMap<String, T>) {
        self.parts.retain(|key, _| records.contains_key(key));
    }

    /// A record moved to another key.
    pub(super) fn move_to(&mut self, from: &str, to: &str) {
        if let Some(parts) = self.parts.remove(from) {
            self.parts.insert(to.to_string(), parts);
        }
    }

    /// `records` as they are saved: with what is kept of them.
    pub(super) fn with<'a, T: Serialize>(
        &'a self,
        records: &'a IndexMap<String, T>,
    ) -> WithKept<'a, T> {
        WithKept {
            records,
            kept: self,
        }
    }
}

pub(super) struct WithKept<'a, T> {
    records: &'a IndexMap<String, T>,
    kept: &'a KeptRecords,
}

impl<T: Serialize> Serialize for WithKept<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (key, record) in self.records {
            match self.kept.parts.get(key) {
                None => map.serialize_entry(key, record)?,
                Some(parts) => {
                    let mut record = serde_json::to_value(record).map_err(S::Error::custom)?;
                    for part in parts {
                        put_back(&mut record, part);
                    }
                    map.serialize_entry(key, &record)?;
                }
            }
        }
        for (key, saved) in &self.kept.unread {
            if !self.records.contains_key(key) {
                map.serialize_entry(key, saved)?;
            }
        }
        map.end()
    }
}
