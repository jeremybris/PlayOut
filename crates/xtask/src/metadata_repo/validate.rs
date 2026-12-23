//! A small JSON Schema validator for schema.json and recomp-schema.json (the port of
//! metadata-repo/scripts/validate.mjs): the keywords those files use ($ref to #/$defs, type, enum, properties,
//! required, additionalProperties: false, items, minLength, maxLength, maxItems, pattern, minimum, maximum). Every
//! string is also refused when it carries HTML tags or script URLs, a game record's key must be its file name, and
//! a recompilation's id, page and file name must all name its repository.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::js::{f64_to_js, js_string, regex_from_js, utf16_len, JS_WHITESPACE_CLASS};

/// schema.json of the repository template: the shape of `games/<key>.json`.
pub fn schema() -> &'static Value {
    static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../../assets/metadata-repo/schema.json"))
            .expect("crates/xtask/assets/metadata-repo/schema.json is JSON")
    });
    &SCHEMA
}

/// recomp-schema.json of the repository template: the shape of `recomps/<owner>__<repo>.json`.
pub fn recomp_schema() -> &'static Value {
    static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../../assets/metadata-repo/recomp-schema.json"
        ))
        .expect("crates/xtask/assets/metadata-repo/recomp-schema.json is JSON")
    });
    &SCHEMA
}

/// Text no string may carry: an HTML tag, a script URL, a control character. Only the ASCII letters ignore case, as in
/// a JavaScript `/i` without `/u` ("ſ" is no "s").
fn unsafe_text() -> &'static [Regex] {
    static UNSAFE_TEXT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        let s = format!("[{JS_WHITESPACE_CLASS}]*");
        [
            r"<[a-zA-Z/!?]".to_string(),
            format!("(?i-u:javascript){s}:"),
            format!("(?i-u:vbscript){s}:"),
            format!("(?i-u:data){s}:{s}(?i-u:text/html)"),
            r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]".to_string(),
        ]
        .iter()
        .map(|source| Regex::new(source).expect("constant regex"))
        .collect()
    });
    &UNSAFE_TEXT
}

/// JavaScript's view of a JSON number: whole numbers are integers however they were written (`13.0`).
fn number_of(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Number(_) => match number_of(value) {
            Some(x) if x.is_finite() && x.fract() == 0.0 => "integer",
            _ => "number",
        },
        Value::String(_) => "string",
        Value::Bool(_) => "boolean",
        Value::Object(_) => "object",
    }
}

fn type_matches(expected: &str, value: &Value) -> bool {
    let actual = type_of(value);
    actual == expected || (expected == "number" && actual == "integer")
}

/// `a === b` for JSON values: primitives by value (numbers as numbers), objects and arrays never.
fn strict_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => number_of(a) == number_of(b),
        (Value::Array(_), _) | (Value::Object(_), _) => false,
        _ => a == b,
    }
}

/// The schema a node stands for: itself, or what its `$ref` (into `#/...`) names.
fn resolve<'a>(node: &'a Value, root: &'a Value) -> Result<&'a Value, String> {
    let Some(reference) = node
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    else {
        return Ok(node);
    };
    let Some(path) = reference.strip_prefix("#/") else {
        return Err(format!("unsupported $ref {reference}"));
    };
    let mut target = root;
    for part in path.split('/') {
        target = target
            .get(part)
            .ok_or_else(|| format!("unsupported $ref {reference}"))?;
    }
    Ok(target)
}

/// Errors of `value` against `node` (a schema or sub-schema of `root`), each '<path>: <problem>'.
pub fn validate(value: &Value, node: &Value, path: &str, root: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let s = match resolve(node, root) {
        Ok(s) => s,
        // PORT-NOTE: the original threw here; a schema it cannot read is reported as an error of the file.
        Err(problem) => return vec![format!("{path}: {problem}")],
    };
    if let Some(expected) = s.get("type").filter(|t| !t.is_null()) {
        let types: Vec<String> = match expected {
            Value::Array(items) => items.iter().map(|t| js_string(Some(t))).collect(),
            other => vec![js_string(Some(other))],
        };
        if !types.iter().any(|t| type_matches(t, value)) {
            errors.push(format!("{path}: must be {}", types.join(" or ")));
            return errors;
        }
    }
    if let Some(allowed) = s.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|e| strict_equal(e, value)) {
            let names: Vec<String> = allowed.iter().map(|e| js_string(Some(e))).collect();
            errors.push(format!("{path}: must be one of {}", names.join(", ")));
        }
    }
    if let Value::String(text) = value {
        let length = utf16_len(text) as f64;
        if let Some(min) = s.get("minLength").and_then(Value::as_f64) {
            if length < min {
                errors.push(format!("{path}: shorter than {}", f64_to_js(min)));
            }
        }
        if let Some(max) = s.get("maxLength").and_then(Value::as_f64) {
            if length > max {
                errors.push(format!("{path}: longer than {}", f64_to_js(max)));
            }
        }
        if let Some(pattern) = s
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            match regex_from_js(pattern) {
                Ok(re) => {
                    if !re.is_match(text) {
                        errors.push(format!("{path}: does not match {pattern}"));
                    }
                }
                Err(_) => errors.push(format!(
                    "{path}: the schema's pattern {pattern} cannot be read"
                )),
            }
        }
        if unsafe_text().iter().any(|re| re.is_match(text)) {
            errors.push(format!(
                "{path}: HTML, script URLs and control characters are not allowed"
            ));
        }
    }
    if let Some(x) = value.is_number().then(|| number_of(value)).flatten() {
        if !x.is_finite() {
            errors.push(format!("{path}: must be a finite number"));
        }
        if let Some(min) = s.get("minimum").and_then(Value::as_f64) {
            if x < min {
                errors.push(format!("{path}: below {}", f64_to_js(min)));
            }
        }
        if let Some(max) = s.get("maximum").and_then(Value::as_f64) {
            if x > max {
                errors.push(format!("{path}: above {}", f64_to_js(max)));
            }
        }
    }
    if let Value::Array(items) = value {
        if let Some(max) = s.get("maxItems").and_then(Value::as_f64) {
            if items.len() as f64 > max {
                errors.push(format!("{path}: more than {} items", f64_to_js(max)));
            }
        }
        if let Some(item_schema) = s.get("items").filter(|i| !i.is_null()) {
            for (i, item) in items.iter().enumerate() {
                errors.extend(validate(item, item_schema, &format!("{path}[{i}]"), root));
            }
        }
    }
    if let Value::Object(map) = value {
        for key in s
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let key = js_string(Some(key));
            if !map.contains_key(&key) {
                errors.push(format!("{path}: missing {key}"));
            }
        }
        for (key, item) in map {
            match s
                .get("properties")
                .and_then(|p| p.get(key))
                .filter(|sub| !sub.is_null())
            {
                Some(sub) => errors.extend(validate(item, sub, &format!("{path}.{key}"), root)),
                None => {
                    if s.get("additionalProperties") == Some(&Value::Bool(false)) {
                        errors.push(format!("{path}: unknown property {key}"));
                    }
                }
            }
        }
    }
    errors
}

/// The result of checking one file: its record when it has no errors.
#[derive(Debug, Clone, PartialEq)]
pub struct FileCheck {
    pub record: Option<Value>,
    pub errors: Vec<String>,
}

/// `JSON.parse(text.replace(/^\uFEFF/, ''))`.
pub(crate) fn parse_json(text: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))
}

/// `basename(fileName).replace(/\.json$/, '')`.
fn file_key(file_name: &str) -> &str {
    let name = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    name.strip_suffix(".json").unwrap_or(name)
}

/// `/^steam-[1-9][0-9]{0,9}$/`
fn is_steam_key(key: &str) -> bool {
    match key.strip_prefix("steam-") {
        Some(id) => {
            (1..=10).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_digit())
                && !id.starts_with('0')
        }
        None => false,
    }
}

/// Errors of a games/<key>.json file's text (its name gives the key it must carry).
pub fn validate_game_file(file_name: &str, text: &str) -> FileCheck {
    let record = match parse_json(text) {
        Ok(record) => record,
        Err(err) => {
            return FileCheck {
                record: None,
                errors: vec![format!("not valid JSON ({err})")],
            }
        }
    };
    let mut errors = validate(&record, schema(), "$", schema());
    let key = file_key(file_name);
    let is_object = record.is_object() || record.is_array();
    if is_object && record.get("key").and_then(Value::as_str) != Some(key) {
        errors.push(format!("$.key: must be \"{key}\" (the file name)"));
    }
    if key.contains("..") || (key.starts_with("steam-") && !is_steam_key(key)) {
        errors.push("file name: not a valid game key".to_string());
    }
    FileCheck {
        record: errors.is_empty().then_some(record),
        errors,
    }
}

/// The file name (without .json) of a recompilation's record: "<owner>__<repo>" in lower case (owners have no
/// '_').
pub fn recomp_file_key(repo: &str) -> String {
    repo.replacen('/', "__", 1).to_lowercase()
}

/// Errors of a recomps/<owner>__<repo>.json file's text (its name must be its repository's).
pub fn validate_recomp_file(file_name: &str, text: &str) -> FileCheck {
    let record = match parse_json(text) {
        Ok(record) => record,
        Err(err) => {
            return FileCheck {
                record: None,
                errors: vec![format!("not valid JSON ({err})")],
            }
        }
    };
    let mut errors = validate(&record, recomp_schema(), "$", recomp_schema());
    let key = file_key(file_name);
    if key.ends_with(".lock") || utf16_len(key) > 200 || key.contains("..") {
        errors.push("file name: not a valid recompilation file name".to_string());
    }
    if record.is_object() {
        let repo = record.get("repo").and_then(Value::as_str).unwrap_or("");
        let name = repo.split('/').nth(1).unwrap_or("");
        if name == "." || name == ".." {
            errors.push("$.repo: not a repository name".to_string());
        }
        if !repo.is_empty() {
            let id = format!("github:{}", repo.to_lowercase());
            if record.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                errors.push(format!(
                    "$.id: must be \"{id}\" (the repository, lower case)"
                ));
            }
            let url = format!("https://github.com/{repo}");
            if record.get("repoUrl").and_then(Value::as_str) != Some(url.as_str()) {
                errors.push(format!("$.repoUrl: must be \"{url}\""));
            }
            if key != recomp_file_key(repo) {
                errors.push(format!(
                    "file name: must be \"{}.json\" (the repository)",
                    recomp_file_key(repo)
                ));
            }
        }
    }
    FileCheck {
        record: errors.is_empty().then_some(record),
        errors,
    }
}
