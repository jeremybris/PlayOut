//! melonDS 1.1 (portable: `<E>\melonDS.toml`).
//!
//! Fullscreen: melonDS has no fullscreen setting; only the `-f` / `--fullscreen` flag starts it fullscreen, and
//! PlayOut's launch command already passes it (`%EMULATOR_MELONDS% -f %ROM%`, as ES-DE does). Nothing is written.
//!
//! Controller: melonDS reads the SDL raw joystick picked by `[Instance0] JoystickID` (0 = the first one) with the
//! integer bindings of `[Instance0.Joystick]` (-1 = unbound, every key's default). On Windows SDL drives an Xbox pad
//! through XInput/RAWINPUT: buttons 0 A, 1 B, 2 X, 3 Y, 4 LB, 5 RB, 6 Back, 7 Start, hat 0 the D-pad, axes 0/1 the
//! left stick. The positional Nintendo layout (DS A = Xbox B) is written as melonDS's own mapping dialog stores it,
//! with the D-pad on hat 0 combined with the left stick. The keyboard table and every HK_* hotkey stay as they are.
//! Written only when all 12 button keys are absent or -1 (melonDS saves every key, -1 when unbound, on exit), so a
//! mapping the user made is kept. An existing JoystickID is kept.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::keys::{js_number, split_lines};
use super::types::PresetContext;

/// `[Instance0.Joystick]` values. A hat binding is 0x100 | hat << 4 | direction (1 up, 2 right, 4 down, 8 left); an
/// axis adds 0x10000 | type << 20 | axis << 24 (type 0 positive, 1 negative) in the upper half.
pub static MELONDS_JOYSTICK: LazyLock<IndexMap<&'static str, i64>> = LazyLock::new(|| {
    IndexMap::from([
        ("A", 1),
        ("B", 0),
        ("X", 3),
        ("Y", 2),
        ("L", 4),
        ("R", 5),
        ("Select", 6),
        ("Start", 7),
        ("Up", 0x101 | (0x10000 | (1 << 20) | (1 << 24))),
        ("Down", 0x104 | (0x10000 | (0 << 20) | (1 << 24))),
        ("Left", 0x108 | (0x10000 | (1 << 20) | (0 << 24))),
        ("Right", 0x102 | (0x10000 | (0 << 20) | (0 << 24))),
    ])
});

static TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\[([^\[\]]+)\]\s*(?:#.*)?$").expect("valid regex"));
static ANY_TABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\[").expect("valid regex"));
static TOML_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*([A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')\s*="#).expect("valid regex")
});
static COMMENT_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#.*$").expect("valid regex"));

/// The bare or quoted key of a `key = value` TOML line, or `None`.
fn toml_key(line: &str) -> Option<&str> {
    let k = TOML_KEY.captures(line)?.get(1)?.as_str();
    if k.starts_with('"') || k.starts_with('\'') {
        Some(&k[1..k.len() - 1])
    } else {
        Some(k)
    }
}

/// Body range [start, end) of `[table]`, or `None`.
fn table_range(lines: &[String], table: &str) -> Option<(usize, usize)> {
    for (i, line) in lines.iter().enumerate() {
        let Some(m) = TABLE.captures(line) else {
            continue;
        };
        if m[1].trim() != table {
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() && !ANY_TABLE.is_match(&lines[end]) {
            end += 1;
        }
        return Some((i + 1, end));
    }
    None
}

/// The raw value text of `key` in `[table]`, or `None`.
fn toml_raw(lines: &[String], table: &str, key: &str) -> Option<String> {
    let (start, end) = table_range(lines, table)?;
    for line in &lines[start..end] {
        if toml_key(line) != Some(key) {
            continue;
        }
        let after = line.find('=').map(|eq| &line[eq + 1..]).unwrap_or("");
        return Some(COMMENT_TAIL.replace(after, "").trim().to_string());
    }
    None
}

/// Sets integer keys of `[table]` (ini.rs's set_toml_values writes strings only, and melonDS reads these as
/// integers), replacing an existing line or adding it after the table's last non-blank line, or appending the table.
fn set_toml_ints<'a>(
    lines: &mut Vec<String>,
    table: &str,
    values: impl IntoIterator<Item = (&'a str, i64)>,
) {
    let mut missing: Vec<String> = Vec::new();
    for (key, value) in values {
        let line = format!("{key} = {value}");
        let Some((start, end)) = table_range(lines, table) else {
            missing.push(line);
            continue;
        };
        if let Some(i) = lines[start..end]
            .iter()
            .position(|l| toml_key(l) == Some(key))
        {
            lines[start + i] = line;
            continue;
        }
        let mut at = end;
        while at > start && lines[at - 1].trim().is_empty() {
            at -= 1;
        }
        lines.insert(at, line);
    }
    if missing.is_empty() {
        return;
    }
    if lines.last().is_some_and(|l| !l.trim().is_empty()) {
        lines.push(String::new());
    }
    lines.push(format!("[{table}]"));
    lines.extend(missing);
}

/// Whether `[Instance0.Joystick]` binds no DS button yet (each key absent or -1).
pub fn joystick_unmapped(lines: &[String]) -> bool {
    MELONDS_JOYSTICK
        .keys()
        .all(|key| match toml_raw(lines, "Instance0.Joystick", key) {
            None => true,
            Some(raw) => js_number(&raw) == -1.0,
        })
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let file = ctx.emu_dir.join("melonDS.toml");
    let original = match tokio::fs::read(&file).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if crate::util::fs::is_missing(&err) => String::new(),
        Err(err) => return Err(err.into()),
    };
    let text = original.strip_prefix('\u{feff}').unwrap_or(&original);
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = if text.is_empty() {
        Vec::new()
    } else {
        let body = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        split_lines(body)
    };

    if !joystick_unmapped(&lines) {
        return Ok(());
    }
    if toml_raw(&lines, "Instance0", "JoystickID").is_none() {
        set_toml_ints(&mut lines, "Instance0", [("JoystickID", 0)]);
    }
    set_toml_ints(
        &mut lines,
        "Instance0.Joystick",
        MELONDS_JOYSTICK.iter().map(|(k, v)| (*k, *v)),
    );
    let out = lines.join(eol) + eol;
    if out == text {
        return Ok(());
    }
    tokio::fs::create_dir_all(&ctx.emu_dir).await?;
    tokio::fs::write(&file, out).await?;
    Ok(())
}
