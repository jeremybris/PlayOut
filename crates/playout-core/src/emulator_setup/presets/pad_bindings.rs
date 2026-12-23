//! Helpers shared by the DuckStation and PCSX2 presets. Both emulators keep a pad's bindings in an INI section
//! (`[Pad1]`, `[Pad2]`, ...) as `Key = Device/Input` lines, and both read a key that is repeated as a list of bindings
//! (DuckStation's INISettingsInterface, PCSX2's multi-key CSimpleIniA), so a pad binding can be added next to the
//! keyboard one without losing it.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::util::text::js_trim;

/// One `key = value` line of a section body (comments and blank lines are not entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IniEntry {
    pub key: String,
    pub value: String,
}

/// A binding: the pad key (`Cross`) and its value (`SDL-0/A`).
pub type Binding = (String, String);

/// A value bound to a game controller rather than the keyboard or mouse.
static PAD_DEVICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?i-u:SDL|XInput|DInput)-").expect("valid regex"));

static SDL_DEVICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^SDL-[0-9]+/").expect("valid regex"));

fn entry_of(line: &str) -> Option<IniEntry> {
    let t = js_trim(line);
    if t.is_empty() || t.starts_with(';') || t.starts_with('#') {
        return None;
    }
    let eq = t.find('=')?;
    Some(IniEntry {
        key: js_trim(&t[..eq]).to_string(),
        value: js_trim(&t[eq + 1..]).to_string(),
    })
}

/// The `key = value` entries of a section body, in file order.
pub fn parse_entries(lines: &[String]) -> Vec<IniEntry> {
    lines.iter().filter_map(|line| entry_of(line)).collect()
}

/// The first value of `key` (case-insensitive), or `None`.
pub fn entry_value(lines: Option<&[String]>, key: &str) -> Option<String> {
    let lines = lines?;
    let k = key.to_lowercase();
    parse_entries(lines)
        .into_iter()
        .find(|e| e.key.to_lowercase() == k)
        .map(|e| e.value)
}

/// Whether a boolean setting is explicitly turned off (`false`, `0`).
pub fn is_false(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("false") || v == "0")
}

/// A binding template with its device index replaced: `SDL-0/A` -> `SDL-<index>/A`.
pub fn for_device(template: &[Binding], index: u32) -> Vec<Binding> {
    template
        .iter()
        .map(|(k, v)| {
            let value = match SDL_DEVICE.find(v) {
                Some(m) => format!("SDL-{index}/{}", &v[m.end()..]),
                None => v.clone(),
            };
            (k.clone(), value)
        })
        .collect()
}

/// `Key = Value` lines.
pub fn binding_lines(bindings: &[Binding]) -> Vec<String> {
    bindings.iter().map(|(k, v)| format!("{k} = {v}")).collect()
}

/// A sorted, case-folded fingerprint of a multiset of bindings (order and spacing do not matter).
fn fingerprint(entries: &[Binding]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|(k, v)| format!("{}={}", k.to_lowercase(), v.to_lowercase()))
        .collect();
    lines.sort();
    lines.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PadDefaults {
    /// The emulator's default controller type for this port (`AnalogController`, `DualShock2`).
    pub type_: String,
    /// Every binding key the controller type has; other keys in the section are settings, not mappings.
    pub binding_keys: Vec<String>,
    /// The bindings the emulator writes by default for this port (the keyboard set for port 1, none for port 2).
    pub defaults: Vec<Binding>,
}

fn type_of(entries: &[IniEntry]) -> Option<&str> {
    entries
        .iter()
        .find(|e| e.key.to_lowercase() == "type")
        .map(|e| e.value.as_str())
}

/// Whether a pad section is missing or still exactly the emulator's own default mapping: its Type is missing or the
/// default type, nothing in it is bound to a game controller, and its bindings (compared as a multiset, ignoring
/// order, case and spacing) are the default ones. Non-binding settings (dead zones, vibration scale, ...) are ignored,
/// since they are kept as they are.
pub fn is_untouched_pad(lines: Option<&[String]>, pad: &PadDefaults) -> bool {
    let Some(lines) = lines else {
        return true;
    };
    let entries = parse_entries(lines);
    if let Some(type_) = type_of(&entries) {
        if type_.to_lowercase() != pad.type_.to_lowercase() {
            return false;
        }
    }
    if entries.iter().any(|e| PAD_DEVICE.is_match(&e.value)) {
        return false;
    }
    let keys: HashSet<String> = pad.binding_keys.iter().map(|k| k.to_lowercase()).collect();
    let bound: Vec<Binding> = entries
        .iter()
        .filter(|e| keys.contains(&e.key.to_lowercase()) && !e.value.is_empty())
        .map(|e| (e.key.clone(), e.value.clone()))
        .collect();
    fingerprint(&bound) == fingerprint(&pad.defaults)
}

/// Whether a pad section is missing or an unused port at its default (`Type = None` or no Type, and no bindings): the
/// port the presets may turn into player 2.
pub fn is_unused_pad(lines: Option<&[String]>, binding_keys: &[String]) -> bool {
    let Some(lines) = lines else {
        return true;
    };
    let entries = parse_entries(lines);
    if let Some(type_) = type_of(&entries) {
        if type_.to_lowercase() != "none" {
            return false;
        }
    }
    let keys: HashSet<String> = binding_keys.iter().map(|k| k.to_lowercase()).collect();
    !entries.iter().any(|e| {
        (keys.contains(&e.key.to_lowercase()) && !e.value.is_empty())
            || PAD_DEVICE.is_match(&e.value)
    })
}

/// Index after the last non-blank line, so trailing blank lines stay at the end of the section.
fn end_of_content(lines: &[String]) -> usize {
    lines
        .iter()
        .rposition(|line| !js_trim(line).is_empty())
        .map_or(0, |i| i + 1)
}

/// Adds binding lines to a section body: each one goes right after the last line of the same key (so
/// `Up = Keyboard/Up` is followed by `Up = SDL-0/DPadUp`), or at the end of the section when the key has no line yet.
/// Lines already present (same key and value) are not added twice. Every existing line is kept.
pub fn add_bindings(lines: &[String], bindings: &[Binding]) -> Vec<String> {
    let mut out: Vec<String> = lines.to_vec();
    for (key, value) in bindings {
        let k = key.to_lowercase();
        let mut last: Option<usize> = None;
        let mut present = false;
        for (i, line) in out.iter().enumerate() {
            let Some(e) = entry_of(line) else { continue };
            if e.key.to_lowercase() != k {
                continue;
            }
            last = Some(i);
            if e.value.to_lowercase() == value.to_lowercase() {
                present = true;
            }
        }
        if present {
            continue;
        }
        let at = match last {
            Some(last) => last + 1,
            None => end_of_content(&out),
        };
        out.insert(at, format!("{key} = {value}"));
    }
    out
}

/// Sets `Type = <type>` in a section body: replaces the first Type line, or puts one first. Other lines are kept.
pub fn set_type(lines: &[String], type_: &str) -> Vec<String> {
    let mut out: Vec<String> = lines.to_vec();
    let found = out
        .iter()
        .position(|line| entry_of(line).is_some_and(|e| e.key.to_lowercase() == "type"));
    match found {
        Some(i) => out[i] = format!("Type = {type_}"),
        None => out.insert(0, format!("Type = {type_}")),
    }
    out
}
