//! Port of `src/main/metadata-edits/schema.ts`: a MetadataEdit as it may cross the API or come from the cloud.
//!
//! PORT-NOTE: the original is a zod schema. Here it is a hand-written reader over `serde_json::Value` with the same
//! rules, the same leniency (unknown keys are dropped, never refused) and zod 4's English wording for the first
//! issue (the only one the original ever shows).

use std::str::FromStr;
use std::sync::LazyLock;

use playout_shared::difficulty::DIFFICULTY_IDS;
use playout_shared::metadata_edit::{
    normalize_controls, ControllerSupport, ControlsEdit, DifficultyEdit, MetadataEdit,
    MetadataEditField, MetadataEditHltb, MetadataEditReviewScore, ReviewSource, VrSupport,
    METADATA_EDIT_FIELDS,
};
use playout_shared::translate_vars;
use regex::Regex;
use serde_json::{Map, Value};

use crate::i18n::t_main;

/// A release date: 'YYYY', 'YYYY-MM' or 'YYYY-MM-DD' with a month 01-12 and a day 01-31, or '' (no date). The rule
/// is written three times, in code that cannot share it, and has to stay the same in all of them: here,
/// RELEASE_DATE_RE in metadata-relay/src/validate.ts (a date this accepted and the relay refused could never be
/// suggested) and the `releaseDate` pattern in metadata-repo/schema.json (the repository's own check).
/// metadata-cloud/repo-template.test.ts runs the three against the same dates.
pub static RELEASE_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[0-9]{4}(?:-(?:0[1-9]|1[0-2])(?:-(?:0[1-9]|[12][0-9]|3[01]))?)?)?$")
        .expect("static regex")
});

/// What the user reads when a date gets past the Edit sheet's own, looser check (the UI's metadata form only looks
/// at the digits) and is refused here: the form's wording, plus what is wrong with a month 13.
pub fn release_date_message() -> String {
    t_main("mainApp.edits.releaseDate", None)
}

/// The first thing wrong with a value (zod's `error.issues[0]`): where it is and why, in zod's English.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataEditIssue {
    /// The keys (and array indexes) leading to the bad value; empty for the value itself.
    pub path: Vec<String>,
    pub message: String,
}

impl MetadataEditIssue {
    /// zod's `issue.path.join('.')`.
    pub fn field(&self) -> String {
        self.path.join(".")
    }
}

type Checked<T> = Result<T, MetadataEditIssue>;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn issue(path: &[&str], message: String) -> MetadataEditIssue {
    MetadataEditIssue {
        path: path.iter().map(|p| p.to_string()).collect(),
        message,
    }
}

/// zod's name for the type of a value it did not expect (`undefined`: the key is absent).
fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn invalid_type(expected: &str, value: Option<&Value>, path: &[&str]) -> MetadataEditIssue {
    issue(
        path,
        format!(
            "Invalid input: expected {expected}, received {}",
            received(value)
        ),
    )
}

/// A limit as JavaScript prints it in a message (`64`, `0.5`).
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// What `String.prototype.trim` strips: JavaScript's white space and line terminators.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// JS `string.length`: UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `.optional()`: an absent key has no value; anything else (null too) goes through `check`.
fn optional<T>(
    object: &Map<String, Value>,
    key: &str,
    check: impl FnOnce(Option<&Value>) -> Checked<T>,
) -> Checked<Option<T>> {
    match object.get(key) {
        None => Ok(None),
        some => check(some).map(Some),
    }
}

/// `z.string()` with an optional `.trim()` first, then `.max(max)`.
fn string(value: Option<&Value>, path: &[&str], trim: bool, max: usize) -> Checked<String> {
    let Some(Value::String(text)) = value else {
        return Err(invalid_type("string", value, path));
    };
    let text = if trim { js_trim(text) } else { text.as_str() };
    if utf16_len(text) > max {
        return Err(issue(
            path,
            format!("Too big: expected string to have <={max} characters"),
        ));
    }
    Ok(text.to_string())
}

/// `list`: `z.array(z.string().trim().max(200)).max(50)`. zod reads the items before it counts them.
fn list(value: Option<&Value>, path: &[&str]) -> Checked<Vec<String>> {
    let Some(Value::Array(items)) = value else {
        return Err(invalid_type("array", value, path));
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let index = index.to_string();
        let mut item_path = path.to_vec();
        item_path.push(&index);
        out.push(string(Some(item), &item_path, true, 200)?);
    }
    if out.len() > 50 {
        return Err(issue(
            path,
            "Too big: expected array to have <=50 items".to_string(),
        ));
    }
    Ok(out)
}

/// `z.number()`: a JSON number (JSON has no NaN or infinity, which zod refuses).
fn number(value: Option<&Value>, path: &[&str]) -> Checked<f64> {
    match value {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(n) if n.is_finite() => Ok(n),
            _ => Err(invalid_type("number", value, path)),
        },
        _ => Err(invalid_type("number", value, path)),
    }
}

fn range(n: f64, path: &[&str], min: f64, max: f64) -> Checked<()> {
    if n < min {
        return Err(issue(
            path,
            format!("Too small: expected number to be >={}", js_number(min)),
        ));
    }
    if n > max {
        return Err(issue(
            path,
            format!("Too big: expected number to be <={}", js_number(max)),
        ));
    }
    Ok(())
}

/// `z.number().min(min).max(max)`.
fn number_between(value: Option<&Value>, path: &[&str], min: f64, max: f64) -> Checked<f64> {
    let n = number(value, path)?;
    range(n, path, min, max)?;
    Ok(n)
}

/// `z.number().int().min(min).max(max)`.
fn integer_between(value: Option<&Value>, path: &[&str], min: i64, max: i64) -> Checked<i64> {
    let n = number(value, path)?;
    if n.fract() != 0.0 {
        return Err(issue(
            path,
            "Invalid input: expected int, received number".to_string(),
        ));
    }
    // zod's int is a safe integer.
    if n > MAX_SAFE_INTEGER {
        return Err(issue(
            path,
            "Too big: expected int to be <9007199254740991".to_string(),
        ));
    }
    if n < -MAX_SAFE_INTEGER {
        return Err(issue(
            path,
            "Too small: expected int to be >-9007199254740991".to_string(),
        ));
    }
    range(n, path, min as f64, max as f64)?;
    Ok(n as i64)
}

/// `z.boolean()`.
fn boolean(value: Option<&Value>, path: &[&str]) -> Checked<bool> {
    match value {
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(invalid_type("boolean", value, path)),
    }
}

/// `z.object(...)`: a plain object (not an array, not null).
fn object<'a>(value: Option<&'a Value>, path: &[&str]) -> Checked<&'a Map<String, Value>> {
    match value {
        Some(Value::Object(map)) => Ok(map),
        _ => Err(invalid_type("object", value, path)),
    }
}

/// `z.enum(values)`: one of the strings, read as `T`. zod says the same of a value of another type, or of none.
fn one_of<T: FromStr>(value: Option<&Value>, path: &[&str], values: &[&str]) -> Checked<T> {
    let picked = match value {
        Some(Value::String(text)) if values.contains(&text.as_str()) => text.parse::<T>().ok(),
        _ => None,
    };
    picked.ok_or_else(|| {
        let message = if let [only] = values {
            format!("Invalid input: expected \"{only}\"")
        } else {
            let options: Vec<String> = values.iter().map(|v| format!("\"{v}\"")).collect();
            format!("Invalid option: expected one of {}", options.join("|"))
        };
        issue(path, message)
    })
}

/// Not strict, like the whole object: unknown keys are dropped, never refused. An older PlayOut (whose controls had
/// only controller and vr) reads a cloud entry with touch / keyboard / lightgun the same way, as controller and vr;
/// one without lightgun (0.9.97 and earlier) drops just that.
fn controls(value: Option<&Value>) -> Checked<ControlsEdit> {
    let map = object(value, &["controls"])?;
    let controller: ControllerSupport = one_of(
        map.get("controller"),
        &["controls", "controller"],
        &["full", "partial", "none"],
    )?;
    let vr: VrSupport = one_of(
        map.get("vr"),
        &["controls", "vr"],
        &["only", "supported", "none"],
    )?;
    Ok(ControlsEdit {
        controller,
        vr,
        touch: optional(map, "touch", |v| boolean(v, &["controls", "touch"]))?,
        keyboard: optional(map, "keyboard", |v| boolean(v, &["controls", "keyboard"]))?,
        lightgun: optional(map, "lightgun", |v| boolean(v, &["controls", "lightgun"]))?,
    })
}

/// `hours`: `z.number().min(0).max(100000).optional()`.
fn hours(map: &Map<String, Value>, key: &str) -> Checked<Option<f64>> {
    optional(map, key, |v| {
        number_between(v, &["hltb", key], 0.0, 100_000.0)
    })
}

fn hltb(value: Option<&Value>) -> Checked<MetadataEditHltb> {
    let map = object(value, &["hltb"])?;
    Ok(MetadataEditHltb {
        main: hours(map, "main")?,
        extra: hours(map, "extra")?,
        completionist: hours(map, "completionist")?,
        solo: hours(map, "solo")?,
    })
}

fn review_score(value: Option<&Value>) -> Checked<MetadataEditReviewScore> {
    let map = object(value, &["reviewScore"])?;
    Ok(MetadataEditReviewScore {
        score: optional(map, "score", |v| {
            number_between(v, &["reviewScore", "score"], 0.0, 100.0)
        })?,
        source: optional(map, "source", |v| {
            one_of::<ReviewSource>(v, &["reviewScore", "source"], &["steam", "igdb", "gmr"])
        })?,
    })
}

/// `releaseDate`: `z.string().trim().regex(RELEASE_DATE_RE, releaseDateMessage())`.
fn release_date(value: Option<&Value>) -> Checked<String> {
    let Some(Value::String(text)) = value else {
        return Err(invalid_type("string", value, &["releaseDate"]));
    };
    let text = js_trim(text);
    if !RELEASE_DATE_RE.is_match(text) {
        return Err(issue(&["releaseDate"], release_date_message()));
    }
    Ok(text.to_string())
}

/// A level, or '' for Default (no pick: Medium).
fn difficulty(value: Option<&Value>) -> Checked<DifficultyEdit> {
    let mut values: Vec<&str> = vec![""];
    values.extend(DIFFICULTY_IDS.iter().map(|id| id.as_str()));
    one_of(value, &["difficulty"], &values)
}

/// A MetadataEdit (shared metadata_edit) as it may cross the API or come from the cloud. Unknown keys are dropped.
/// The TS `metadataEditSchema.safeParse(raw)`: the edit as read (not yet `compact`ed), or the first issue.
pub fn metadata_edit_schema(raw: &Value) -> Result<MetadataEdit, MetadataEditIssue> {
    let map = object(Some(raw), &[])?;
    Ok(MetadataEdit {
        title: optional(map, "title", |v| string(v, &["title"], true, 300))?,
        description: optional(map, "description", |v| {
            string(v, &["description"], false, 20_000)
        })?,
        short_description: optional(map, "shortDescription", |v| {
            string(v, &["shortDescription"], false, 2000)
        })?,
        release_date: optional(map, "releaseDate", release_date)?,
        developers: optional(map, "developers", |v| list(v, &["developers"]))?,
        publishers: optional(map, "publishers", |v| list(v, &["publishers"]))?,
        genres: optional(map, "genres", |v| list(v, &["genres"]))?,
        tags: optional(map, "tags", |v| list(v, &["tags"]))?,
        local_players: optional(map, "localPlayers", |v| {
            integer_between(v, &["localPlayers"], 0, 64)
        })?,
        controls: optional(map, "controls", controls)?,
        hltb: optional(map, "hltb", hltb)?,
        review_score: optional(map, "reviewScore", review_score)?,
        difficulty: optional(map, "difficulty", difficulty)?,
    })
}

/// The TS `metadataEditFieldsSchema.safeParse(raw)`: `z.array(z.enum(METADATA_EDIT_FIELDS)).max(50)`.
pub fn metadata_edit_fields_schema(
    raw: &Value,
) -> Result<Vec<MetadataEditField>, MetadataEditIssue> {
    let Value::Array(items) = raw else {
        return Err(invalid_type("array", Some(raw), &[]));
    };
    let values: Vec<&str> = METADATA_EDIT_FIELDS.iter().map(|f| f.as_str()).collect();
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let index = index.to_string();
        out.push(one_of::<MetadataEditField>(
            Some(item),
            &[index.as_str()],
            &values,
        )?);
    }
    if out.len() > 50 {
        return Err(issue(
            &[],
            "Too big: expected array to have <=50 items".to_string(),
        ));
    }
    Ok(out)
}

/// The TS `metadataEditFieldsSchema.parse(raw)`: the fields, or an error for a list that is not one.
///
/// PORT-NOTE: zod's error message is the JSON list of its issues; here it is the first issue as a sentence
/// (`<where>: <why>`), which a person can read.
pub fn parse_metadata_edit_fields(raw: &Value) -> anyhow::Result<Vec<MetadataEditField>> {
    metadata_edit_fields_schema(raw).map_err(|issue| {
        let field = issue.field();
        if field.is_empty() {
            anyhow::anyhow!("{}", issue.message)
        } else {
            anyhow::anyhow!("{field}: {}", issue.message)
        }
    })
}

/// Drop the keys whose value is undefined (zod keeps them as `undefined` on optional fields).
///
/// PORT-NOTE: an absent field is `None` here, on the edit and inside `hltb` / `reviewScore`, so only the controls
/// are left to tidy.
fn compact(mut edit: MetadataEdit) -> MetadataEdit {
    // touch / keyboard / lightgun only when true (a false one says the same as none).
    if let Some(controls) = &edit.controls {
        edit.controls = Some(normalize_controls(controls));
    }
    edit
}

/// Validate an edit (the API); an error on a bad one. Its message is shown to the user as it is (the Edit sheet's
/// save), so it is a sentence, not zod's JSON list of issues.
pub fn parse_metadata_edit(raw: &Value) -> anyhow::Result<MetadataEdit> {
    let issue = match metadata_edit_schema(raw) {
        Ok(edit) => return Ok(compact(edit)),
        Err(issue) => issue,
    };
    let field = issue.field();
    if field == "releaseDate" && matches!(raw.get("releaseDate"), Some(Value::String(_))) {
        return Err(anyhow::anyhow!(release_date_message()));
    }
    let message = if field.is_empty() {
        t_main(
            "mainApp.edits.cannotSave",
            Some(&translate_vars! { "why" => issue.message.as_str() }),
        )
    } else {
        t_main(
            "mainApp.edits.cannotSaveField",
            Some(&translate_vars! { "field" => field.as_str(), "why" => issue.message.as_str() }),
        )
    };
    Err(anyhow::anyhow!(message))
}

/// Validate an edit from an untrusted file (the cloud's all.json): None for a bad one.
pub fn safe_parse_metadata_edit(raw: &Value) -> Option<MetadataEdit> {
    metadata_edit_schema(raw).ok().map(compact)
}

/// An edit as the cloud may carry it: a review score's 'gmr' source (Game Mag Ratings) is local only (older PlayOut
/// versions drop a whole cloud entry with a source they do not know, and the repository's check refuses it), so the
/// score goes without a source (a PC laying it on keeps its own score's source: shared metadata_edit).
///
/// PORT-NOTE: always a copy (the original hands back the same object when there is nothing to take out).
pub fn for_cloud(edit: &MetadataEdit) -> MetadataEdit {
    let mut out = edit.clone();
    let Some(score) = out.review_score.as_mut() else {
        return out;
    };
    if score.source != Some(ReviewSource::Gmr) {
        return out;
    }
    score.source = None;
    if score.score.is_none() {
        out.review_score = None;
    }
    out
}
