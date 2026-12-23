//! `cargo xtask metadata-repo build-all [repository folder]` (the port of metadata-repo/scripts/build-all.mjs).
//!
//! Rebuilds all.json from games/*.json and recomps/*.json:
//!   { "generatedAt": "<ISO time>", "relayUrl": "<config.json relayUrl>", "games": { "<key>": <fields>, ... },
//!     "recomps": [ { "id", "repo", "repoUrl", "game", "systemId", "blurb"?, "addedAt"? }, ... ] }
//! `recomps` (the recompilations added in PlayOut's Recompilations browser and approved) is newer than the rest:
//! an older PlayOut ignores it. Invalid files are left out and reported; the command then fails so the run shows
//! red. all.json is only rewritten when its games, recompilations or relay changed, so a push that changes nothing
//! makes no commit.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use super::validate::{parse_json, validate_game_file, validate_recomp_file};
use crate::js::{cmp_utf16, is_nullish, js_string, js_trim, js_truthy, stringify};

/// `JSON.parse` of a file without its byte order mark, or `None` when it cannot be read.
fn read_json(file: &Path) -> Option<Value> {
    parse_json(&std::fs::read_to_string(file).ok()?).ok()
}

/// The `.json` file names of `dir`, sorted; none when the folder does not exist.
///
/// PORT-NOTE: sorted, where the original took the file system's order (which only decided the order invalid
/// files are reported in).
fn json_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    names
}

/// `Object.fromEntries([...entries].sort(by key))`: the keys in code-unit order, except that JavaScript lists
/// array-index keys ("620") first, in ascending order.
fn sorted_object(mut entries: Vec<(String, Value)>) -> Map<String, Value> {
    entries.sort_by(|(a, _), (b, _)| cmp_utf16(a, b));
    let index_of = |key: &str| -> Option<u32> {
        let canonical = !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_digit())
            && (key.len() == 1 || !key.starts_with('0'));
        if canonical {
            key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
        } else {
            None
        }
    };
    let mut indexes: Vec<(u32, &(String, Value))> = entries
        .iter()
        .filter_map(|entry| index_of(&entry.0).map(|n| (n, entry)))
        .collect();
    indexes.sort_by_key(|(n, _)| *n);
    let mut out = Map::new();
    for (_, (key, value)) in indexes {
        out.insert(key.clone(), value.clone());
    }
    for (key, value) in &entries {
        if index_of(key).is_none() {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// What all.json carries of one recompilation file (updatedAt stays in the file).
fn recomp_row(record: &Value) -> Value {
    let mut row = Map::new();
    for key in ["id", "repo", "repoUrl"] {
        row.insert(key.into(), record.get(key).cloned().unwrap_or(Value::Null));
    }
    row.insert(
        "game".into(),
        json!(js_trim(&js_string(record.get("game")))),
    );
    row.insert(
        "systemId".into(),
        record.get("systemId").cloned().unwrap_or(Value::Null),
    );
    for key in ["blurb", "addedAt"] {
        if let Some(value) = record.get(key).filter(|v| js_truthy(Some(v))) {
            row.insert(key.into(), value.clone());
        }
    }
    Value::Object(row)
}

/// A file [`build_all`] left out, with why.
#[derive(Debug, Clone, PartialEq)]
pub struct Invalid {
    pub file: String,
    pub errors: Vec<String>,
}

/// What [`build_all`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildAllResult {
    /// all.json was rewritten.
    pub written: bool,
    /// The number of valid games.
    pub count: usize,
    /// The number of valid recompilations.
    pub recomps: usize,
    pub invalid: Vec<Invalid>,
}

/// Build all.json in `root`; returns what it did. `now`: the `generatedAt` of a rewritten file (an ISO time).
pub fn build_all(root: &Path, now: &str) -> Result<BuildAllResult> {
    let games_dir = root.join("games");
    let mut games: Vec<(String, Value)> = Vec::new();
    let mut invalid: Vec<Invalid> = Vec::new();
    for name in json_files(&games_dir) {
        let text = std::fs::read_to_string(games_dir.join(&name))
            .with_context(|| format!("cannot read games/{name}"))?;
        let checked = validate_game_file(&name, &text);
        match checked.record {
            Some(record) => games.push((
                js_string(record.get("key")),
                record.get("fields").cloned().unwrap_or(Value::Null),
            )),
            None => invalid.push(Invalid {
                file: format!("games/{name}"),
                errors: checked.errors,
            }),
        }
    }
    let recomps_dir = root.join("recomps");
    let mut recomps: Vec<Value> = Vec::new();
    for name in json_files(&recomps_dir) {
        let text = std::fs::read_to_string(recomps_dir.join(&name))
            .with_context(|| format!("cannot read recomps/{name}"))?;
        let checked = validate_recomp_file(&name, &text);
        match checked.record {
            Some(record) => recomps.push(recomp_row(&record)),
            None => invalid.push(Invalid {
                file: format!("recomps/{name}"),
                errors: checked.errors,
            }),
        }
    }
    let id_of = |row: &Value| js_string(row.get("id"));
    recomps.sort_by(|a, b| cmp_utf16(&id_of(a), &id_of(b)));
    let config = read_json(&root.join("config.json")).unwrap_or_else(|| json!({}));
    let relay_url = config
        .get("relayUrl")
        .and_then(Value::as_str)
        .filter(|url| super::is_relay_url(url))
        .unwrap_or("");
    let count = games.len();
    let recomp_count = recomps.len();

    let mut next = Map::new();
    next.insert("relayUrl".into(), json!(relay_url));
    next.insert("games".into(), Value::Object(sorted_object(games)));
    next.insert("recomps".into(), Value::Array(recomps));

    let current = read_json(&root.join("all.json")).unwrap_or_else(|| json!({}));
    let or = |key: &str, fallback: Value| -> Value {
        if is_nullish(current.get(key)) {
            fallback
        } else {
            current[key].clone()
        }
    };
    let mut seen = Map::new();
    seen.insert("relayUrl".into(), or("relayUrl", json!("")));
    seen.insert("games".into(), or("games", json!({})));
    seen.insert("recomps".into(), or("recomps", json!([])));
    let same = stringify(&Value::Object(seen), 0) == stringify(&Value::Object(next.clone()), 0);
    if !same {
        let mut out = Map::new();
        out.insert("generatedAt".into(), json!(now));
        out.extend(next);
        let file = root.join("all.json");
        std::fs::write(&file, format!("{}\n", stringify(&Value::Object(out), 2)))
            .with_context(|| format!("cannot write {}", file.display()))?;
    }
    Ok(BuildAllResult {
        written: !same,
        count,
        recomps: recomp_count,
        invalid,
    })
}

/// The command: build all.json in `args[0]` (the repository template when none is named). `Ok(false)`: invalid
/// files were left out.
pub fn run(workspace: &Path, args: &[String]) -> Result<bool> {
    let root = match args.first() {
        Some(folder) => std::path::absolute(folder).unwrap_or_else(|_| folder.into()),
        None => super::template_dir(workspace),
    };
    let result = build_all(&root, &crate::build_screenshot_manifest::now_iso())?;
    for bad in &result.invalid {
        for e in &bad.errors {
            println!("::error file={}::{e}", bad.file);
        }
    }
    println!(
        "{} game(s) and {} recompilation(s) in all.json; {}; {} invalid file(s) left out",
        result.count,
        result.recomps,
        if result.written {
            "rewritten"
        } else {
            "unchanged"
        },
        result.invalid.len()
    );
    Ok(result.invalid.is_empty())
}
