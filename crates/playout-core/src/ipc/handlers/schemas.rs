// The zod schemas of handlers.ts, as functions.
//
// PORT-NOTE: the API is typed here (`playout_shared::api::PlayOutApi`), so a wrong type, a missing field or an
// unknown key cannot reach a handler the way it could cross Electron's IPC: what is left of each schema is its
// ranges, lengths and patterns, checked on the typed value. The two exported schemas (`userLaunchSchema`,
// `userPatchSchema`) keep their whole shape, over JSON: the handlers pass the typed patch through them, so a field
// the schema does not list is dropped and one it refuses is an error, exactly as before.

use std::sync::LazyLock;

use anyhow::{anyhow, bail};
use playout_shared::launch_options::OPTION_ID_PATTERN;
use playout_shared::overlay::{DYNAMIC_FPS, POWER_CHOICES};
use playout_shared::types::{GameLaunchUserData, GameUserPatch};
use regex::Regex;
use serde_json::{Map, Value};

type R<T> = anyhow::Result<T>;

/// A string's length as JavaScript counts it (UTF-16 code units): what zod's `.min()` / `.max()` compare.
pub(super) fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `z.string().min(min).max(max)`.
pub(super) fn string_between<'a>(what: &str, text: &'a str, min: usize, max: usize) -> R<&'a str> {
    let len = js_len(text);
    if len < min {
        if min == 1 {
            bail!("{what}: must not be empty");
        }
        bail!("{what}: must be at least {min} characters");
    }
    if len > max {
        bail!("{what}: must be at most {max} characters");
    }
    Ok(text)
}

/// `idSchema`: a library game id.
pub(super) fn id_schema(id: &str) -> R<&str> {
    string_between("id", id, 1, 500)
}

/// `pathSchema`.
pub(super) fn path_schema(path: &str) -> R<&str> {
    string_between("path", path, 1, 4096)
}

/// `streamIdSchema`: remote game ids are `remote:<hostId>:<hostGameId>`, longer than library ids.
pub(super) fn stream_id_schema(id: &str) -> R<&str> {
    string_between("id", id, 1, 600)
}

/// `addressSchema`: trimmed, then 1 to 255 characters.
pub(super) fn address_schema(address: &str) -> R<String> {
    let trimmed = js_trim(address);
    string_between("address", trimmed, 1, 255)?;
    Ok(trimmed.to_string())
}

static PIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{4}$").expect("static regex"));

/// `pinSchema`.
pub(super) fn pin_schema(pin: &str) -> R<&str> {
    if !PIN.is_match(pin) {
        bail!("The PIN is 4 digits");
    }
    Ok(pin)
}

/// `recompIdSchema`: "<host>:<owner>/<repo>[#<game slug>]".
pub(super) fn recomp_id_schema(id: &str) -> R<&str> {
    string_between("recompId", id, 1, 500)
}

/// `recompTagSchema`.
pub(super) fn recomp_tag_schema(tag: &str) -> R<&str> {
    string_between("tag", tag, 1, 200)
}

/// `recompNeedSchema`.
pub(super) fn recomp_need_schema(need: &str) -> R<&str> {
    string_between("needId", need, 1, 200)
}

/// `vrModIdSchema`: the list's slugs.
pub(super) fn vr_mod_id_schema(id: &str) -> R<&str> {
    string_between("modId", id, 1, 300)
}

/// `optionIdSchema`: launch option ids (shared/launch-options.ts OPTION_ID_PATTERN).
pub(super) fn option_id_schema(id: &str) -> R<&str> {
    if !OPTION_ID_PATTERN.is_match(id) {
        bail!("launch option id: not a launch option id");
    }
    Ok(id)
}

static ABSOLUTE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-zA-Z]:[\\/]|\\\\|/)").expect("static regex"));

/// `absolutePathSchema`.
pub(super) fn absolute_path_schema(path: &str) -> R<&str> {
    path_schema(path)?;
    if !ABSOLUTE_PATH.is_match(path) {
        bail!("Not an absolute path");
    }
    Ok(path)
}

/// `z.number().int().min(min).max(max)` of a number that may not be whole.
pub(super) fn int_between(what: &str, value: f64, min: f64, max: f64) -> R<i64> {
    if !value.is_finite() || value.fract() != 0.0 {
        bail!("{what}: must be a whole number");
    }
    if value < min {
        bail!("{what}: must be at least {min}");
    }
    if value > max {
        bail!("{what}: must be at most {max}");
    }
    Ok(value as i64)
}

/// `z.number().min(min).max(max)`: NaN and the infinities are no numbers to zod.
pub(super) fn number_between(what: &str, value: f64, min: f64, max: f64) -> R<f64> {
    if !value.is_finite() {
        bail!("{what}: must be a number");
    }
    if value < min {
        bail!("{what}: must be at least {min}");
    }
    if value > max {
        bail!("{what}: must be at most {max}");
    }
    Ok(value)
}

/// `z.array(..).max(max)`.
pub(super) fn at_most<T>(what: &str, items: &[T], max: usize) -> R<()> {
    if items.len() > max {
        bail!("{what}: at most {max} entries");
    }
    Ok(())
}

/// JavaScript's `String.prototype.trim`: white space and line terminators, the BOM included (and U+0085, which only
/// Unicode counts, not).
pub(super) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

// ---------------------------------------------------------------------------------------------------------------
// userLaunchSchema / userPatchSchema
// ---------------------------------------------------------------------------------------------------------------

fn object<'a>(what: &str, value: &'a Value) -> R<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| anyhow!("{what}: must be an object"))
}

/// `.strict()`: a key the schema does not list is refused.
fn strict(what: &str, map: &Map<String, Value>, keys: &[&str]) -> R<()> {
    for key in map.keys() {
        if !keys.contains(&key.as_str()) {
            bail!("{what}: unrecognized key '{key}'");
        }
    }
    Ok(())
}

fn string(what: &str, value: &Value) -> R<String> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{what}: must be a string"))
}

/// `z.string().max(max)`.
fn string_max(what: &str, value: &Value, max: usize) -> R<Value> {
    let text = string(what, value)?;
    string_between(what, &text, 0, max)?;
    Ok(Value::String(text))
}

/// `z.string().trim().min(1).max(max)`: the trimmed text is what is kept.
fn trimmed_name(what: &str, value: &Value, max: usize) -> R<Value> {
    let text = string(what, value)?;
    let trimmed = js_trim(&text);
    string_between(what, trimmed, 1, max)?;
    Ok(Value::String(trimmed.to_string()))
}

fn boolean(what: &str, value: &Value) -> R<Value> {
    if !value.is_boolean() {
        bail!("{what}: must be true or false");
    }
    Ok(value.clone())
}

/// `z.literal(true)`.
fn literal_true(what: &str, value: &Value) -> R<Value> {
    if value != &Value::Bool(true) {
        bail!("{what}: must be true");
    }
    Ok(Value::Bool(true))
}

fn array<'a>(what: &str, value: &'a Value, max: usize) -> R<&'a Vec<Value>> {
    let items = value
        .as_array()
        .ok_or_else(|| anyhow!("{what}: must be a list"))?;
    at_most(what, items, max)?;
    Ok(items)
}

fn option_id(what: &str, value: &Value) -> R<Value> {
    let id = string(what, value)?;
    option_id_schema(&id).map_err(|_| anyhow!("{what}: not a launch option id"))?;
    Ok(Value::String(id))
}

fn option_ids(what: &str, value: &Value, max: usize) -> R<Value> {
    array(what, value, max)?
        .iter()
        .map(|id| option_id(what, id))
        .collect::<R<Vec<Value>>>()
        .map(Value::Array)
}

/// `z.record(optionIdSchema, <value>)`.
fn option_record(what: &str, value: &Value, entry: impl Fn(&str, &Value) -> R<Value>) -> R<Value> {
    let mut out = Map::new();
    for (key, item) in object(what, value)? {
        option_id_schema(key).map_err(|_| anyhow!("{what}: '{key}' is not a launch option id"))?;
        out.insert(key.clone(), entry(what, item)?);
    }
    Ok(Value::Object(out))
}

fn absolute_path(what: &str, value: &Value) -> R<Value> {
    let path = string(what, value)?;
    string_between(what, &path, 1, 4096)?;
    if !ABSOLUTE_PATH.is_match(&path) {
        bail!("{what}: Not an absolute path");
    }
    Ok(Value::String(path))
}

static USER_OPTION_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^user:[0-9a-f-]{8,40}$").expect("static regex"));

/// `userLaunchOptionSchema`: a program the user added.
fn user_launch_option(value: &Value) -> R<Value> {
    let what = "launch.added";
    let map = object(what, value)?;
    strict(what, map, &["id", "name", "spec", "isPlay", "source"])?;
    let required = |key: &str| {
        map.get(key)
            .ok_or_else(|| anyhow!("{what}.{key}: required"))
    };
    let mut out = Map::new();

    let id = string("launch.added.id", required("id")?)?;
    if !USER_OPTION_ID.is_match(&id) {
        bail!("launch.added.id: not a user launch option id");
    }
    out.insert("id".into(), Value::String(id));
    out.insert(
        "name".into(),
        trimmed_name("launch.added.name", required("name")?, 80)?,
    );

    let spec_what = "launch.added.spec";
    let spec = object(spec_what, required("spec")?)?;
    strict(spec_what, spec, &["kind", "file", "args", "cwd"])?;
    if spec.get("kind") != Some(&Value::String("exec".into())) {
        bail!("{spec_what}.kind: must be 'exec'");
    }
    let mut spec_out = Map::new();
    spec_out.insert("kind".into(), Value::String("exec".into()));
    spec_out.insert(
        "file".into(),
        absolute_path(
            "launch.added.spec.file",
            spec.get("file")
                .ok_or_else(|| anyhow!("{spec_what}.file: required"))?,
        )?,
    );
    let args = array(
        "launch.added.spec.args",
        spec.get("args")
            .ok_or_else(|| anyhow!("{spec_what}.args: required"))?,
        50,
    )?
    .iter()
    .map(|arg| string_max("launch.added.spec.args", arg, 500))
    .collect::<R<Vec<Value>>>()?;
    spec_out.insert("args".into(), Value::Array(args));
    if let Some(cwd) = spec.get("cwd") {
        spec_out.insert("cwd".into(), absolute_path("launch.added.spec.cwd", cwd)?);
    }
    out.insert("spec".into(), Value::Object(spec_out));

    out.insert(
        "isPlay".into(),
        boolean("launch.added.isPlay", required("isPlay")?)?,
    );
    if required("source")? != &Value::String("user".into()) {
        bail!("launch.added.source: must be 'user'");
    }
    out.insert("source".into(), Value::String("user".into()));
    Ok(Value::Object(out))
}

/// `userLaunchSchema`, over JSON: the checked value (names trimmed), or why it is refused.
fn user_launch_value(value: &Value) -> R<Value> {
    let what = "launch";
    let map = object(what, value)?;
    strict(
        what,
        map,
        &[
            "added",
            "hidden",
            "names",
            "args",
            "order",
            "offered",
            "defaultId",
            "alwaysAsk",
            "steamDialog",
        ],
    )?;
    let mut out = Map::new();
    // Written in the schema's order, as zod builds its output.
    if let Some(added) = map.get("added") {
        let items = array("launch.added", added, 20)?
            .iter()
            .map(user_launch_option)
            .collect::<R<Vec<Value>>>()?;
        out.insert("added".into(), Value::Array(items));
    }
    if let Some(hidden) = map.get("hidden") {
        out.insert("hidden".into(), option_ids("launch.hidden", hidden, 60)?);
    }
    if let Some(names) = map.get("names") {
        out.insert(
            "names".into(),
            option_record("launch.names", names, |what, name| {
                trimmed_name(what, name, 80)
            })?,
        );
    }
    if let Some(args) = map.get("args") {
        out.insert(
            "args".into(),
            option_record("launch.args", args, |what, text| {
                string_max(what, text, 2000)
            })?,
        );
    }
    if let Some(order) = map.get("order") {
        out.insert("order".into(), option_ids("launch.order", order, 80)?);
    }
    if let Some(offered) = map.get("offered") {
        out.insert("offered".into(), option_ids("launch.offered", offered, 60)?);
    }
    if let Some(default_id) = map.get("defaultId") {
        out.insert(
            "defaultId".into(),
            option_id("launch.defaultId", default_id)?,
        );
    }
    if let Some(always_ask) = map.get("alwaysAsk") {
        out.insert(
            "alwaysAsk".into(),
            literal_true("launch.alwaysAsk", always_ask)?,
        );
    }
    if let Some(steam_dialog) = map.get("steamDialog") {
        out.insert(
            "steamDialog".into(),
            literal_true("launch.steamDialog", steam_dialog)?,
        );
    }
    Ok(Value::Object(out))
}

/// `userLaunchSchema.parse(value)`: the user's launch options state (GameUserData.launch); never the store's or the
/// folder's entries themselves.
pub fn parse_user_launch(value: &Value) -> anyhow::Result<GameLaunchUserData> {
    Ok(serde_json::from_value(user_launch_value(value)?)?)
}

/// A `.nullable().optional()` field of `userPatchSchema.user`: absent stays absent, null stays null.
fn nullable(
    out: &mut Map<String, Value>,
    map: &Map<String, Value>,
    key: &str,
    check: impl FnOnce(&str, &Value) -> R<Value>,
) -> R<()> {
    match map.get(key) {
        None => {}
        Some(Value::Null) => {
            out.insert(key.to_string(), Value::Null);
        }
        Some(value) => {
            out.insert(key.to_string(), check(&format!("user.{key}"), value)?);
        }
    }
    Ok(())
}

fn user_patch_value(value: &Value) -> R<Value> {
    let map = object("patch", value)?;
    let mut out = Map::new();
    for key in ["favorite", "hidden", "completed"] {
        if let Some(flag) = map.get(key) {
            out.insert(key.to_string(), boolean(key, flag)?);
        }
    }
    if let Some(user) = map.get("user") {
        let user = object("user", user)?;
        let mut user_out = Map::new();
        nullable(&mut user_out, user, "titleOverride", |what, v| {
            string_max(what, v, 300)
        })?;
        nullable(&mut user_out, user, "emulatorId", |what, v| {
            string_max(what, v, 100)
        })?;
        nullable(&mut user_out, user, "extraArgs", |what, v| {
            string_max(what, v, 2000)
        })?;
        nullable(&mut user_out, user, "launch", |_, v| user_launch_value(v))?;
        nullable(&mut user_out, user, "installSize", |what, v| {
            let size = v
                .as_f64()
                .ok_or_else(|| anyhow!("{what}: must be a number"))?;
            if size <= 0.0 {
                bail!("{what}: must be greater than 0");
            }
            // As a whole number: JSON may write it `5.0` or `1e9`.
            Ok(Value::from(int_between(what, size, 1.0, 1e15)?))
        })?;
        nullable(&mut user_out, user, "customMedia", |what, v| {
            let mut media = Map::new();
            for (kind, path) in object(what, v)? {
                media.insert(kind.clone(), Value::String(string(what, path)?));
            }
            Ok(Value::Object(media))
        })?;
        nullable(&mut user_out, user, "notes", |what, v| {
            string_max(what, v, 5000)
        })?;
        nullable(&mut user_out, user, "preferredCopy", boolean)?;
        nullable(&mut user_out, user, "performance", |what, v| {
            let performance = object(what, v)?;
            strict(what, performance, &["profile", "targetFps"])?;
            let profile = performance
                .get("profile")
                .and_then(Value::as_str)
                .filter(|name| POWER_CHOICES.iter().any(|choice| choice.as_str() == *name))
                .ok_or_else(|| anyhow!("{what}.profile: not a power profile"))?;
            let mut performance_out = Map::new();
            performance_out.insert("profile".into(), Value::String(profile.to_string()));
            if let Some(fps) = performance.get("targetFps") {
                let number = fps
                    .as_f64()
                    .ok_or_else(|| anyhow!("{what}.targetFps: must be a number"))?;
                let number = int_between(
                    "user.performance.targetFps",
                    number,
                    DYNAMIC_FPS.min as f64,
                    DYNAMIC_FPS.max as f64,
                )?;
                performance_out.insert("targetFps".into(), Value::from(number));
            }
            Ok(Value::Object(performance_out))
        })?;
        nullable(&mut user_out, user, "playlist", |what, v| {
            array(what, v, 2000)?
                .iter()
                .map(|entry| {
                    let text = string(what, entry)?;
                    string_between(what, &text, 1, 1024)?;
                    Ok(Value::String(text))
                })
                .collect::<R<Vec<Value>>>()
                .map(Value::Array)
        })?;
        out.insert("user".into(), Value::Object(user_out));
    }
    Ok(Value::Object(out))
}

/// `userPatchSchema.parse(value)`: what `updateGame` accepts from the screens. Keys the schema does not list (the
/// user's metadata edit among them: it has its own calls) are dropped; a value out of range or of the wrong type is
/// an error.
///
/// PORT-NOTE: `customMedia` was any record of strings to zod; its keys are the typed art kinds here, so another
/// key is refused instead of being stored.
pub fn parse_user_patch(value: &Value) -> anyhow::Result<GameUserPatch> {
    Ok(serde_json::from_value(user_patch_value(value)?)?)
}
