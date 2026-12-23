//! `cargo xtask i18n-check [code ...] [--missing]` (the port of scripts/i18n-check.mjs): translation coverage
//! (docs/TRANSLATING.md).
//!
//! Compares every language in crates/playout-shared/assets/i18n/locales (the original's src/shared/i18n/locales)
//! with English, the source: how many English strings it has, which are still missing (they show in English until
//! translated), and the errors a translation must not have: keys English does not have (a typo, or a key English
//! removed) and {variables} English does not use. Fails on errors, not when only translations are missing.
//! `--missing` lists every missing key (by default the first 20 per language).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::Value;

use crate::js::{is_nullish, js_string, js_truthy};

const SOURCE: &str = "en";
const LANGUAGE_FILE: &str = "_language.json";
/// `/_(zero|one|two|few|many|other)$/`
const PLURAL_SUFFIXES: &[&str] = &["_zero", "_one", "_two", "_few", "_many", "_other"];

/// The locales folder of the workspace at `root`.
pub fn locales_dir(root: &Path) -> PathBuf {
    root.join("crates")
        .join("playout-shared")
        .join("assets")
        .join("i18n")
        .join("locales")
}

/// One language folder as read from disk.
#[derive(Debug, Clone, Default)]
pub struct Language {
    pub code: String,
    /// The content of `_language.json`.
    pub info: Value,
    /// "namespace.path" -> string.
    pub messages: IndexMap<String, String>,
    /// Files that could not be read.
    pub problems: Vec<String>,
}

/// Nested JSON objects of strings as "namespace.path" -> string (the same flattening as
/// playout_shared::i18n::core).
pub fn flatten(value: &Value, prefix: &str, out: &mut IndexMap<String, String>) {
    match value {
        Value::String(text) => {
            out.insert(prefix.to_string(), text.clone());
        }
        Value::Object(map) => {
            for (key, item) in map {
                flatten(item, &format!("{prefix}.{key}"), out);
            }
        }
        _ => {}
    }
}

/// The names of `dir`'s entries that `keep` accepts, sorted.
///
/// PORT-NOTE: the original took them in the file system's order, which is sorted on Windows only; sorting makes
/// the report the same everywhere.
fn sorted_names(dir: &Path, keep: impl Fn(&std::fs::DirEntry) -> bool) -> Result<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| keep(entry))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    Ok(names)
}

/// Read the language `code` of the locales folder.
pub fn read_language(locales: &Path, code: &str) -> Result<Language> {
    let dir = locales.join(code);
    let mut language = Language {
        code: code.to_string(),
        info: Value::Object(Default::default()),
        ..Default::default()
    };
    for file in sorted_names(&dir, |entry| {
        entry.file_name().to_string_lossy().ends_with(".json")
    })? {
        let text = std::fs::read_to_string(dir.join(&file))
            .with_context(|| format!("cannot read {code}/{file}"))?;
        let data: Value = match serde_json::from_str(&text) {
            Ok(data) => data,
            Err(err) => {
                language
                    .problems
                    .push(format!("{code}/{file}: not valid JSON ({err})"));
                continue;
            }
        };
        if file == LANGUAGE_FILE {
            language.info = data;
        } else {
            flatten(
                &data,
                file.strip_suffix(".json").unwrap_or(&file),
                &mut language.messages,
            );
        }
    }
    Ok(language)
}

/// The `{variables}` of a text, in order.
pub fn placeholders(text: &str) -> Vec<String> {
    // `\w` is ASCII in JavaScript.
    let re = Regex::new(r"\{([A-Za-z0-9_]+)\}").expect("constant regex");
    re.captures_iter(text).map(|m| m[1].to_string()).collect()
}

fn is_plural(key: &str) -> bool {
    PLURAL_SUFFIXES.iter().any(|suffix| key.ends_with(suffix))
}

/// A key without its plural form (`items_one` -> `items`).
pub fn base(key: &str) -> &str {
    PLURAL_SUFFIXES
        .iter()
        .find_map(|suffix| key.strip_suffix(suffix))
        .unwrap_or(key)
}

/// Write the coverage report of the locales folder to `out`; the number of errors found.
///
/// `only`: the language codes to report (all when empty). `list_all`: list every missing key.
pub fn check(
    locales: &Path,
    only: &[String],
    list_all: bool,
    out: &mut dyn Write,
) -> Result<usize> {
    let codes = sorted_names(locales, |entry| {
        entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
            && entry.path().join(LANGUAGE_FILE).exists()
    })?;
    if !codes.iter().any(|c| c == SOURCE) {
        anyhow::bail!(
            "No {SOURCE} folder with {LANGUAGE_FILE} in {}",
            locales.display()
        );
    }

    let english = read_language(locales, SOURCE)?;
    let mut english_bases: IndexMap<&str, Vec<&str>> = IndexMap::new();
    for (key, text) in &english.messages {
        english_bases.entry(base(key)).or_default().push(text);
    }
    // A plural's forms count as one string: translated once any form of it is.
    let units: Vec<&str> = english_bases.keys().copied().collect();

    let mut errors = english.problems.len();
    for p in &english.problems {
        writeln!(out, "  error: {p}")?;
    }
    let namespaces: HashSet<&str> = units
        .iter()
        .map(|k| k.split('.').next().unwrap_or(k))
        .collect();
    writeln!(
        out,
        "English: {} strings in {} namespaces\n",
        units.len(),
        namespaces.len()
    )?;

    for code in codes
        .iter()
        .filter(|c| *c != SOURCE && (only.is_empty() || only.contains(c)))
    {
        let lang = read_language(locales, code)?;
        let translated_bases: HashSet<&str> = lang.messages.keys().map(|k| base(k)).collect();
        let missing: Vec<&str> = units
            .iter()
            .copied()
            .filter(|k| !translated_bases.contains(k))
            .collect();
        let extra: Vec<&str> = lang
            .messages
            .keys()
            .map(String::as_str)
            .filter(|k| !english_bases.contains_key(base(k)))
            .collect();
        let mut bad_vars: Vec<String> = Vec::new();
        for (key, text) in &lang.messages {
            let mut allowed: IndexSet<String> = english_bases
                .get(base(key))
                .into_iter()
                .flatten()
                .flat_map(|text| placeholders(text))
                .collect();
            if is_plural(key) {
                allowed.insert("count".to_string());
            }
            for name in placeholders(text) {
                if !allowed.contains(&name) {
                    bad_vars.push(format!("{key}: {{{name}}}"));
                }
            }
        }
        let done = units.len() - missing.len();
        // `Math.floor((done / units.length) * 100)`
        let percent = if units.is_empty() {
            100
        } else {
            ((done as f64 / units.len() as f64) * 100.0).floor() as u64
        };
        let tags = if js_truthy(lang.info.get("machineTranslated")) {
            " [machine translated]"
        } else {
            ""
        };
        let name = if is_nullish(lang.info.get("name")) {
            code.clone()
        } else {
            js_string(lang.info.get("name"))
        };
        writeln!(
            out,
            "{name} ({code}){tags}: {done}/{} ({percent}%)",
            units.len()
        )?;
        if !js_truthy(lang.info.get("nativeName")) {
            writeln!(out, "  note: {LANGUAGE_FILE} has no nativeName")?;
        }
        let shown = if list_all {
            &missing[..]
        } else {
            &missing[..missing.len().min(20)]
        };
        for key in shown {
            writeln!(out, "  missing: {key}")?;
        }
        if shown.len() < missing.len() {
            writeln!(
                out,
                "  ... and {} more (--missing lists them all)",
                missing.len() - shown.len()
            )?;
        }
        for p in &lang.problems {
            writeln!(out, "  error: {p}")?;
        }
        for key in &extra {
            writeln!(out, "  error: not in English: {key}")?;
        }
        for v in &bad_vars {
            writeln!(out, "  error: variable not in English: {v}")?;
        }
        errors += lang.problems.len() + extra.len() + bad_vars.len();
        writeln!(out)?;
    }

    if errors > 0 {
        writeln!(
            out,
            "{errors} error(s): fix them before sharing the translation."
        )?;
    }
    Ok(errors)
}

/// The command. `Ok(false)`: the translations have errors.
pub fn run(root: &Path, args: &[String]) -> Result<bool> {
    let list_all = args.iter().any(|a| a == "--missing");
    let only: Vec<String> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect();
    let stdout = std::io::stdout();
    let errors = check(&locales_dir(root), &only, list_all, &mut stdout.lock())?;
    Ok(errors == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &Path, name: &str, value: Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(name),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn report(locales: &Path, only: &[&str], list_all: bool) -> (usize, String) {
        let mut out = Vec::new();
        let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
        let errors = check(locales, &only, list_all, &mut out).unwrap();
        (errors, String::from_utf8(out).unwrap())
    }

    fn locales() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let en = dir.path().join("en");
        write(
            &en,
            LANGUAGE_FILE,
            json!({ "name": "English", "nativeName": "English" }),
        );
        write(
            &en,
            "app.json",
            json!({
                "title": "PlayOut",
                "hello": "Hello {name}",
                "games_one": "{count} game",
                "games_other": "{count} games",
                "menu": { "open": "Open", "close": "Close" }
            }),
        );
        dir
    }

    #[test]
    fn counts_a_plural_as_one_string_and_lists_what_is_missing() {
        let dir = locales();
        let es = dir.path().join("es");
        write(
            &es,
            LANGUAGE_FILE,
            json!({ "name": "Spanish", "nativeName": "Español", "machineTranslated": true }),
        );
        write(
            &es,
            "app.json",
            json!({ "title": "PlayOut", "games_many": "{count} juegos", "menu": { "open": "Abrir" } }),
        );
        let (errors, text) = report(dir.path(), &[], false);
        assert_eq!(errors, 0);
        assert_eq!(
            text,
            "English: 5 strings in 1 namespaces\n\n\
             Spanish (es) [machine translated]: 3/5 (60%)\n  missing: app.hello\n  missing: app.menu.close\n\n"
        );
    }

    #[test]
    fn reports_keys_and_variables_english_does_not_have_as_errors() {
        let dir = locales();
        let fr = dir.path().join("fr");
        write(&fr, LANGUAGE_FILE, json!({}));
        write(
            &fr,
            "app.json",
            json!({ "titel": "PlayOut", "hello": "Bonjour {nom}", "games_few": "{count} {n} jeux" }),
        );
        std::fs::write(fr.join("broken.json"), "{ not json").unwrap();
        let (errors, text) = report(dir.path(), &[], false);
        assert_eq!(errors, 4);
        assert!(
            text.contains("fr (fr): 2/5 (40%)\n  note: _language.json has no nativeName\n"),
            "{text}"
        );
        assert!(
            text.contains("  error: fr/broken.json: not valid JSON ("),
            "{text}"
        );
        assert!(
            text.contains("  error: not in English: app.titel\n"),
            "{text}"
        );
        assert!(
            text.contains("  error: variable not in English: app.hello: {nom}\n"),
            "{text}"
        );
        assert!(
            text.contains("  error: variable not in English: app.games_few: {n}\n"),
            "{text}"
        );
        assert!(
            text.ends_with("4 error(s): fix them before sharing the translation.\n"),
            "{text}"
        );
    }

    #[test]
    fn shows_the_first_twenty_missing_keys_unless_asked_for_all() {
        let dir = tempfile::tempdir().unwrap();
        let en = dir.path().join("en");
        write(
            &en,
            LANGUAGE_FILE,
            json!({ "name": "English", "nativeName": "English" }),
        );
        let many: serde_json::Map<String, Value> =
            (0..25).map(|i| (format!("k{i:02}"), json!("x"))).collect();
        write(&en, "a.json", Value::Object(many));
        let de = dir.path().join("de");
        write(
            &de,
            LANGUAGE_FILE,
            json!({ "name": "German", "nativeName": "Deutsch" }),
        );
        // A folder without _language.json is no language; a language not asked for is not reported.
        write(&dir.path().join("notes"), "a.json", json!({ "k00": "x" }));
        write(
            &dir.path().join("it"),
            LANGUAGE_FILE,
            json!({ "name": "Italian", "nativeName": "Italiano" }),
        );

        let (errors, text) = report(dir.path(), &["de"], false);
        assert_eq!(errors, 0);
        assert_eq!(text.matches("  missing: ").count(), 20);
        assert!(
            text.contains("  ... and 5 more (--missing lists them all)\n"),
            "{text}"
        );
        assert!(!text.contains("Italian"), "{text}");
        let (_, all) = report(dir.path(), &["de"], true);
        assert_eq!(all.matches("  missing: ").count(), 25);
        assert!(!all.contains("more (--missing"), "{all}");
    }

    #[test]
    fn needs_the_english_folder() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("es"), LANGUAGE_FILE, json!({}));
        let mut out = Vec::new();
        let err = check(dir.path(), &[], false, &mut out)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("No en folder with _language.json in "),
            "{err}"
        );
    }

    // The shipped translations must be free of errors (missing strings are fine).
    #[test]
    fn the_shipped_locales_have_no_errors() {
        let (errors, text) = report(&locales_dir(&crate::workspace_root()), &[], false);
        assert_eq!(errors, 0, "{text}");
    }
}
