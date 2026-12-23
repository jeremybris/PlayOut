//! The language files themselves (docs/TRANSLATING.md): every translation stays in step with English, and every key
//! the code asks for exists in English.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use super::core::{build_catalogs, placeholders, Catalog, LANGUAGE_FILE, SOURCE_LANGUAGE};
use super::{languages, locale_files, resolve_language};

static CATALOGS: LazyLock<IndexMap<String, Catalog>> =
    LazyLock::new(|| build_catalogs(locale_files()));

fn english() -> &'static IndexMap<String, String> {
    &CATALOGS
        .get(SOURCE_LANGUAGE)
        .expect("English is always there")
        .messages
}

/// "x_one" / "x_other" are the plural forms of "x".
static PLURAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"_(zero|one|two|few|many|other)$").unwrap());

fn base_key(key: &str) -> String {
    PLURAL.replace(key, "").into_owned()
}

/// Every English string for a key, its plural forms included.
fn english_forms(key: &str) -> Vec<&'static String> {
    let base = base_key(key);
    english()
        .iter()
        .filter(|(k, _)| **k == base || base_key(k) == base)
        .map(|(_, v)| v)
        .collect()
}

#[test]
fn have_english_and_english_is_not_machine_translated() {
    assert_eq!(
        CATALOGS
            .get(SOURCE_LANGUAGE)
            .map(|c| c.info.machine_translated),
        Some(false)
    );
    assert_eq!(languages()[0].code, SOURCE_LANGUAGE);
    assert!(!english().is_empty());
}

#[test]
fn give_every_language_a_name_in_itself() {
    for lang in languages() {
        assert!(!lang.native_name.is_empty(), "{}", lang.code);
        assert_eq!(resolve_language(Some(&lang.code)), lang.code);
    }
}

#[test]
fn hold_only_strings_objects_for_grouping() {
    fn walk(value: &Value, path: &str, bad: &mut Vec<String>) {
        match value {
            Value::String(_) => {}
            Value::Object(map) => {
                for (k, v) in map {
                    walk(v, &format!("{path}.{k}"), bad);
                }
            }
            _ => bad.push(path.to_string()),
        }
    }
    let mut bad: Vec<String> = Vec::new();
    for (path, data) in locale_files() {
        if !path.ends_with(&format!("/{LANGUAGE_FILE}.json")) {
            walk(data, path, &mut bad);
        }
    }
    assert_eq!(bad, Vec::<String>::new());
}

// The TS file made one test per language ("<code>: has no key English lacks"); here one test covers them all and
// names the language in what it reports.
#[test]
fn every_language_has_no_key_english_lacks() {
    let mut extra: Vec<String> = Vec::new();
    for (code, catalog) in CATALOGS.iter() {
        if code == SOURCE_LANGUAGE {
            continue;
        }
        for key in catalog.messages.keys() {
            if !english().contains_key(key) && english_forms(key).is_empty() {
                extra.push(format!("{code}: {key}"));
            }
        }
    }
    assert_eq!(extra, Vec::<String>::new());
}

#[test]
fn every_language_uses_only_the_variables_english_uses() {
    let mut wrong: Vec<String> = Vec::new();
    for (code, catalog) in CATALOGS.iter() {
        if code == SOURCE_LANGUAGE {
            continue;
        }
        for (key, text) in &catalog.messages {
            let mut allowed: HashSet<String> = english_forms(key)
                .into_iter()
                .flat_map(|form| placeholders(form))
                .collect();
            // A plural's count is always passed, even when the English form spells it out ("One game").
            if PLURAL.is_match(key) {
                allowed.insert("count".to_string());
            }
            for name in placeholders(text) {
                if !allowed.contains(&name) {
                    wrong.push(format!("{code}: {key}: {{{name}}}"));
                }
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every source file under `dir` that `wanted` accepts, skipping node_modules, locales and build output.
fn source_files(dir: &Path, wanted: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let full = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if full.is_dir() {
            if name != "node_modules" && name != "locales" && name != "target" {
                source_files(&full, wanted, out);
            }
        } else if wanted(&name) {
            out.push(full);
        }
    }
}

static BLOCK_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").unwrap());
static LINE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*//.*$").unwrap());

/// Comments may show example keys: only code counts.
fn without_comments(text: &str) -> String {
    let text = BLOCK_COMMENT.replace_all(text, "");
    LINE_COMMENT.replace_all(&text, "").into_owned()
}

/// The literal keys `call` finds in `text`. The JS pattern began with the look-behind `(?<![\w$.])`, which the regex
/// crate does not have: the character before each match is checked by hand instead (`methods` lets a '.' through).
fn called_keys(call: &Regex, methods: bool, text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for caps in call.captures_iter(text) {
        let whole = caps.get(0).expect("group 0 always matches");
        let before = text[..whole.start()].chars().next_back();
        if before.is_some_and(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || (c == '.' && !methods)
        }) {
            continue;
        }
        if let Some(key) = caps.iter().skip(1).flatten().next() {
            keys.push(key.as_str().to_string());
        }
    }
    keys
}

struct Scan {
    missing: Vec<String>,
    checked: usize,
}

fn scan(src: &Path, files: &[PathBuf], uses_i18n: &Regex, call: &Regex, methods: bool) -> Scan {
    let mut result = Scan {
        missing: Vec::new(),
        checked: 0,
    };
    for file in files {
        let Ok(raw) = fs::read_to_string(file) else {
            continue;
        };
        let text = without_comments(&raw);
        if !uses_i18n.is_match(&text) {
            continue;
        }
        for key in called_keys(call, methods, &text) {
            result.checked += 1;
            if english().contains_key(&key) || !english_forms(&key).is_empty() {
                continue;
            }
            let relative = file.strip_prefix(src).unwrap_or(file);
            result
                .missing
                .push(format!("{}: {key}", relative.display()));
        }
    }
    result
}

/// The Rust port's own code: every way it asks for a literal key, in files that use i18n. A component's translator is a
/// value here (`t.t("key")`, `self.t.tv("key", vars)`), so unlike the TS scan this one counts method calls too.
#[test]
fn keys_used_in_the_code_exist_in_english() {
    let src = workspace_root().join("crates");
    let mut files = Vec::new();
    source_files(
        &src,
        &|name| name.ends_with(".rs") && !name.ends_with("_tests.rs"),
        &mut files,
    );
    let call = Regex::new(r#"(?:t|tv|t_main|tr|tm|tm_err)!?\(\s*"([^'"`$\\]+?)""#).unwrap();
    let uses_i18n = Regex::new(r"\bi18n\b").unwrap();
    let result = scan(&src, &files, &uses_i18n, &call, true);
    assert_eq!(result.missing, Vec::<String>::new());
    // Settings > System alone asks for dozens: a scan that finds none is broken.
    assert!(result.checked > 20, "only {} keys found", result.checked);
}

/// The original test, over the original TypeScript, for as long as the reference copy sits in upstream/: the language
/// files were copied from there, so they must still hold every key that code asks for.
#[test]
fn keys_used_in_the_upstream_code_exist_in_english() {
    let src = workspace_root().join("upstream").join("src");
    if !src.is_dir() {
        // The reference source is not part of a packaged copy of the port.
        return;
    }
    let ts = Regex::new(r"\.tsx?$").unwrap();
    let ts_test = Regex::new(r"\.test\.tsx?$").unwrap();
    let mut files = Vec::new();
    source_files(
        &src,
        &|name| ts.is_match(name) && !ts_test.is_match(name),
        &mut files,
    );
    // t('key') / tMain('key') with a literal key (not obj.t(...), not a template with ${...}). The JS pattern closed
    // with a back-reference to the opening quote; the key cannot hold any quote, so three alternatives say the same.
    let call = Regex::new(r#"(?:t|tMain)\(\s*(?:'([^'"`$\\]+?)'|"([^'"`$\\]+?)"|`([^'"`$\\]+?)`)"#)
        .unwrap();
    // Files that use the translations import one of the i18n modules.
    let uses_i18n = Regex::new(r#"from\s+['"][^'"]*\bi18n(?:/[^'"]*)?['"]"#).unwrap();
    let result = scan(&src, &files, &uses_i18n, &call, false);
    assert_eq!(result.missing, Vec::<String>::new());
    assert!(result.checked > 20, "only {} keys found", result.checked);
}
