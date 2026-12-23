//! Line-based config editors for the emulator setup (docs/emulator-setup.md, "Config helpers"; port of
//! `src/main/emulator-setup/ini.ts`). Each one changes only the lines of the keys it is given, keeps every other line
//! (comments included) as it was, keeps the file's line endings, and writes UTF-8 without a BOM. A file that is not
//! changed is not rewritten. The INI editors take an `encoding` option: 'latin1' maps every byte to one character and
//! back, so an ANSI file (Model 2's EMULATOR.INI) keeps its non-ASCII bytes through a round trip.

use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::util::fs::error_code;
use crate::util::text::{is_js_whitespace, js_trim};

/// How a file's bytes are read and written: UTF-8 (the default), or byte-preserving 'latin1' for ANSI files.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum TextEncoding {
    #[default]
    #[serde(rename = "utf8")]
    Utf8,
    #[serde(rename = "latin1")]
    Latin1,
}

impl TextEncoding {
    pub fn as_str(&self) -> &'static str {
        match self {
            TextEncoding::Utf8 => "utf8",
            TextEncoding::Latin1 => "latin1",
        }
    }
}

impl FromStr for TextEncoding {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "utf8" => Ok(TextEncoding::Utf8),
            "latin1" => Ok(TextEncoding::Latin1),
            other => Err(anyhow::anyhow!("unknown text encoding: {other}")),
        }
    }
}

/// How [`set_ini_values`] writes a line: `key = value` ('spaced', the default) or `key=value` ('tight').
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IniStyle {
    #[default]
    #[serde(rename = "spaced")]
    Spaced,
    #[serde(rename = "tight")]
    Tight,
}

impl IniStyle {
    pub fn as_str(&self) -> &'static str {
        match self {
            IniStyle::Spaced => "spaced",
            IniStyle::Tight => "tight",
        }
    }
}

impl FromStr for IniStyle {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "spaced" => Ok(IniStyle::Spaced),
            "tight" => Ok(IniStyle::Tight),
            other => Err(anyhow::anyhow!("unknown ini style: {other}")),
        }
    }
}

/// The line endings [`replace_ini_section`] gives a file it creates: CRLF (the default) or LF.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IniEol {
    #[default]
    #[serde(rename = "crlf")]
    Crlf,
    #[serde(rename = "lf")]
    Lf,
}

impl IniEol {
    pub fn as_str(&self) -> &'static str {
        match self {
            IniEol::Crlf => "crlf",
            IniEol::Lf => "lf",
        }
    }
}

impl FromStr for IniEol {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "crlf" => Ok(IniEol::Crlf),
            "lf" => Ok(IniEol::Lf),
            other => Err(anyhow::anyhow!("unknown line ending: {other}")),
        }
    }
}

/// The options of [`set_ini_values`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetIniValuesOptions {
    pub style: Option<IniStyle>,
    pub encoding: Option<TextEncoding>,
}

/// The options of [`read_ini_section`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadIniSectionOptions {
    pub encoding: Option<TextEncoding>,
}

/// The options of [`replace_ini_section`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplaceIniSectionOptions {
    pub eol: Option<IniEol>,
    pub encoding: Option<TextEncoding>,
}

struct TextFile {
    lines: Vec<String>,
    eol: &'static str,
    /// Whether the text ends with a line break (kept as found; new files get one).
    final_eol: bool,
    original: Option<String>,
}

/// JS `String.prototype.trimStart`.
fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// The text without its last line break (`text.replace(/\r?\n$/, '')`), or `None` when it does not end with one.
fn strip_final_eol(text: &str) -> Option<&str> {
    let rest = text.strip_suffix('\n')?;
    Some(rest.strip_suffix('\r').unwrap_or(rest))
}

/// `text.split(/\r?\n/)`: a CR belongs to the line break only when an LF follows it, so one at the end of the text
/// stays part of the last line.
fn split_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some((line, after)) = rest.split_once('\n') {
        lines.push(line.strip_suffix('\r').unwrap_or(line).to_string());
        rest = after;
    }
    lines.push(rest.to_string());
    lines
}

/// Node's `buffer.toString(encoding)`.
fn decode(bytes: &[u8], encoding: TextEncoding) -> String {
    match encoding {
        TextEncoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        TextEncoding::Latin1 => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// Node's `Buffer.from(text, encoding)`: 'latin1' keeps the low byte of every UTF-16 unit.
fn encode(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Latin1 => text
            .encode_utf16()
            .map(|unit| (unit & 0xFF) as u8)
            .collect(),
    }
}

async fn read_text(
    file: &Path,
    new_eol: &'static str,
    encoding: Option<TextEncoding>,
) -> io::Result<TextFile> {
    let encoding = encoding.unwrap_or_default();
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(err) => {
            if error_code(&err) != "ENOENT" {
                return Err(err);
            }
            return Ok(TextFile {
                lines: Vec::new(),
                eol: new_eol,
                final_eol: true,
                original: None,
            });
        }
    };
    let original = decode(&bytes, encoding);
    let (lines, eol, final_eol) = {
        let text: &str = if encoding == TextEncoding::Utf8 {
            original.strip_prefix('\u{FEFF}').unwrap_or(&original)
        } else {
            &original
        };
        let eol = if text.contains("\r\n") {
            "\r\n"
        } else if text.contains('\n') {
            "\n"
        } else {
            new_eol
        };
        if text.is_empty() {
            (Vec::new(), eol, true)
        } else {
            let stripped = strip_final_eol(text);
            (
                split_lines(stripped.unwrap_or(text)),
                eol,
                stripped.is_some(),
            )
        }
    };
    Ok(TextFile {
        lines,
        eol,
        final_eol,
        original: Some(original),
    })
}

async fn write_text(file: &Path, f: &TextFile, encoding: Option<TextEncoding>) -> io::Result<()> {
    let text = if f.lines.is_empty() {
        String::new()
    } else {
        let mut text = f.lines.join(f.eol);
        if f.final_eol {
            text.push_str(f.eol);
        }
        text
    };
    if f.original.as_deref() == Some(text.as_str()) {
        return Ok(());
    }
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(file, encode(&text, encoding.unwrap_or_default())).await
}

/// Index after the last non-blank line in [start, end), or `start` when all are blank.
fn insertion_point(lines: &[String], start: usize, end: usize) -> usize {
    let mut i = end;
    while i > start {
        if !js_trim(&lines[i - 1]).is_empty() {
            return i;
        }
        i -= 1;
    }
    start
}

/// Appends a block at the end of the file, separated from earlier content by a blank line.
fn append_block(lines: &mut Vec<String>, block: Vec<String>) {
    if lines.last().is_some_and(|last| !js_trim(last).is_empty()) {
        lines.push(String::new());
    }
    lines.extend(block);
}

/// JS `\s`, for the `regex` crate (whose own `\s` has U+0085 and not the BOM).
const S: &str = r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
/// JS `[^\s=#]`.
const NOT_S_EQ_HASH: &str = r"[^\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}=#]";
/// JS `.` (anything but a line terminator).
const DOT: &str = r"[^\n\r\x{2028}\x{2029}]";

fn re(pattern: String) -> Regex {
    Regex::new(&pattern).expect("static regex")
}

/// `/^\s*\[([^\]]*)\]\s*$/`
static INI_SECTION: LazyLock<Regex> = LazyLock::new(|| re(format!(r"^{S}*\[([^\]]*)\]{S}*$")));

/// The [start, end) body range of the first `[section]` (case-insensitive), or `None`.
fn ini_section_range(lines: &[String], section: &str) -> Option<(usize, usize)> {
    let wanted = js_trim(section).to_lowercase();
    for (i, line) in lines.iter().enumerate() {
        let Some(m) = INI_SECTION.captures(line) else {
            continue;
        };
        if js_trim(&m[1]).to_lowercase() != wanted {
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() && !INI_SECTION.is_match(&lines[end]) {
            end += 1;
        }
        return Some((i + 1, end));
    }
    None
}

/// Sets `key = value` lines (`style` 'spaced', the default) or `key=value` lines ('tight') under `[section]` of an INI
/// file, creating the file and the section when missing.
/// - Section names compare case-insensitively; the first matching section is used.
/// - Keys compare case-insensitively against uncommented lines (comments start with ';' or '#'); the first match is
///   replaced, keeping the file's spelling of the key. A commented `;key=` line is left alone.
/// - A missing key is added after the last non-blank line of its section.
/// - New files use CRLF.
/// - `encoding` 'latin1' keeps the bytes of an ANSI file as they are (default 'utf8').
pub async fn set_ini_values(
    file: impl AsRef<Path>,
    section: &str,
    values: &IndexMap<String, String>,
    options: Option<SetIniValuesOptions>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let options = options.unwrap_or_default();
    let sep = if options.style == Some(IniStyle::Tight) {
        "="
    } else {
        " = "
    };
    let mut f = read_text(file, "\r\n", options.encoding).await?;

    let mut missing: Vec<String> = Vec::new();
    for (key, value) in values {
        let Some((start, end)) = ini_section_range(&f.lines, section) else {
            missing.push(format!("{key}{sep}{value}"));
            continue;
        };
        let wanted = key.to_lowercase();
        let mut done = false;
        for i in start..end {
            let replacement = {
                let line = &f.lines[i];
                let t = js_trim_start(line);
                if t.starts_with(';') || t.starts_with('#') {
                    continue;
                }
                let Some(eq) = t.find('=') else {
                    continue;
                };
                let name = js_trim(&t[..eq]);
                if name.to_lowercase() != wanted {
                    continue;
                }
                format!("{}{name}{sep}{value}", &line[..line.len() - t.len()])
            };
            f.lines[i] = replacement;
            done = true;
            break;
        }
        if !done {
            let at = insertion_point(&f.lines, start, end);
            f.lines.insert(at, format!("{key}{sep}{value}"));
        }
    }
    if !missing.is_empty() {
        let mut block = vec![format!("[{section}]")];
        block.extend(missing);
        append_block(&mut f.lines, block);
    }
    write_text(file, &f, options.encoding).await?;
    Ok(())
}

/// `/^\s*\[([^[\]]+)\]\s*(?:#.*)?$/`
static TOML_TABLE: LazyLock<Regex> =
    LazyLock::new(|| re(format!(r"^{S}*\[([^\[\]]+)\]{S}*(?:#{DOT}*)?$")));
/// `/^\s*\[/`
static TOML_ANY_TABLE: LazyLock<Regex> = LazyLock::new(|| re(format!(r"^{S}*\[")));
/// `/^\s*([A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')\s*=/`
static TOML_KEY: LazyLock<Regex> = LazyLock::new(|| {
    re(format!(
        r#"^{S}*([A-Za-z0-9_-]+|"(?:[^"\\]|\\{DOT})*"|'[^']*'){S}*="#
    ))
});

/// A TOML basic string: `"..."` with backslashes, quotes and control characters escaped.
fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            // TOML requires control characters to be escaped.
            '\u{0000}'..='\u{001f}' | '\u{007f}' => {
                escaped.push_str(&format!("\\u{:04x}", c as u32));
            }
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

/// The bare or quoted key of a `key = value` TOML line, or `None`.
fn toml_key(line: &str) -> Option<&str> {
    let m = TOML_KEY.captures(line)?;
    let k = m.get(1)?.as_str();
    if k.starts_with('"') || k.starts_with('\'') {
        // A quoted key is at least its two quotes.
        Some(&k[1..k.len() - 1])
    } else {
        Some(k)
    }
}

/// Sets string keys in a TOML file: `key = "value"` in `[table]`, or at the root (before the first table header) when
/// `table` is `None`. Table and key names compare exactly (TOML is case-sensitive). New files use LF.
pub async fn set_toml_values(
    file: impl AsRef<Path>,
    table: Option<&str>,
    values: &IndexMap<String, String>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let mut f = read_text(file, "\n", None).await?;

    let range = |lines: &[String]| -> Option<(usize, usize)> {
        let Some(table) = table else {
            let mut end = 0;
            while end < lines.len() && !TOML_ANY_TABLE.is_match(&lines[end]) {
                end += 1;
            }
            return Some((0, end));
        };
        for (i, line) in lines.iter().enumerate() {
            let Some(m) = TOML_TABLE.captures(line) else {
                continue;
            };
            if js_trim(&m[1]) != table {
                continue;
            }
            let mut end = i + 1;
            while end < lines.len() && !TOML_ANY_TABLE.is_match(&lines[end]) {
                end += 1;
            }
            return Some((i + 1, end));
        }
        None
    };

    let mut missing: Vec<String> = Vec::new();
    for (key, value) in values {
        let line = format!("{key} = {}", toml_string(value));
        let Some((start, end)) = range(&f.lines) else {
            missing.push(line);
            continue;
        };
        match (start..end).find(|&i| toml_key(&f.lines[i]) == Some(key.as_str())) {
            Some(i) => f.lines[i] = line,
            None => {
                let at = insertion_point(&f.lines, start, end);
                f.lines.insert(at, line);
            }
        }
    }
    if !missing.is_empty() {
        // Only a named table can be missing (the root always has a range).
        let mut block = vec![format!("[{}]", table.unwrap_or("null"))];
        block.extend(missing);
        append_block(&mut f.lines, block);
    }
    write_text(file, &f, None).await?;
    Ok(())
}

/// A YAML scalar: plain when safe, otherwise single-quoted.
fn yaml_scalar(value: &str) -> String {
    let plain_safe = !value.is_empty()
        && value == js_trim(value)
        && !value.starts_with([
            '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%',
            '@', '`',
        ])
        && !value.contains(": ")
        && !value.contains(" #")
        && !value.ends_with(':');
    if plain_safe {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

/// Sets top-level `key: value` lines of a YAML file (keys may contain slashes, like RPCS3's `/dev_hdd0/`). Only lines
/// that start at column 0 with the literal key followed by ':' are matched; every other line is kept. Missing keys are
/// appended. New files use LF.
pub async fn set_yaml_top_level(
    file: impl AsRef<Path>,
    values: &IndexMap<String, String>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let mut f = read_text(file, "\n", None).await?;
    for (key, value) in values {
        let line = format!("{key}: {}", yaml_scalar(value));
        let prefix = format!("{key}:");
        let found = f.lines.iter().position(|l| match l.strip_prefix(&prefix) {
            Some(rest) => rest.is_empty() || rest.starts_with(is_js_whitespace),
            None => false,
        });
        match found {
            Some(i) => f.lines[i] = line,
            None => {
                let at = insertion_point(&f.lines, 0, f.lines.len());
                f.lines.insert(at, line);
            }
        }
    }
    write_text(file, &f, None).await?;
    Ok(())
}

/// MAME's option name column: names are padded to 26 columns.
const MAME_NAME_WIDTH: usize = 26;

fn mame_value(value: &str) -> String {
    if value.contains('#') || value != js_trim(value) || value.is_empty() {
        format!("\"{value}\"")
    } else {
        value.to_string()
    }
}

/// Sets options of a MAME .ini (`name<spaces>value` lines, `#` comments). The value is replaced and the name padded
/// to 26 columns as MAME writes it; values with '#' or edge spaces are double-quoted. Missing options are appended.
/// New files use CRLF.
pub async fn set_mame_ini(
    file: impl AsRef<Path>,
    values: &IndexMap<String, String>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let mut f = read_text(file, "\r\n", None).await?;
    for (key, value) in values {
        // JS string lengths are UTF-16 units.
        let length = key.encode_utf16().count();
        let name = if length < MAME_NAME_WIDTH {
            format!("{key}{}", " ".repeat(MAME_NAME_WIDTH - length))
        } else {
            format!("{key} ")
        };
        let line = format!("{name}{}", mame_value(value));
        let found = f.lines.iter().position(|l| {
            let t = js_trim(l);
            if t.is_empty() || t.starts_with('#') {
                return false;
            }
            t.split(is_js_whitespace).next() == Some(key.as_str())
        });
        match found {
            Some(i) => f.lines[i] = line,
            None => {
                let at = insertion_point(&f.lines, 0, f.lines.len());
                f.lines.insert(at, line);
            }
        }
    }
    write_text(file, &f, None).await?;
    Ok(())
}

/// `/^\s*([^\s=#]+)\s*=/`
static RETROARCH_KEY: LazyLock<Regex> =
    LazyLock::new(|| re(format!(r"^{S}*({NOT_S_EQ_HASH}+){S}*=")));

/// Sets `key = "value"` lines of a RetroArch .cfg (values always double-quoted; RetroArch reads quoted values
/// literally, so backslashes stay as they are). Missing keys are appended. New files use CRLF.
pub async fn set_retro_arch_cfg(
    file: impl AsRef<Path>,
    values: &IndexMap<String, String>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let mut f = read_text(file, "\r\n", None).await?;
    for (key, value) in values {
        let line = format!("{key} = \"{value}\"");
        let found = f.lines.iter().position(|l| {
            RETROARCH_KEY
                .captures(l)
                .is_some_and(|m| &m[1] == key.as_str())
        });
        match found {
            Some(i) => f.lines[i] = line,
            None => {
                let at = insertion_point(&f.lines, 0, f.lines.len());
                f.lines.insert(at, line);
            }
        }
    }
    write_text(file, &f, None).await?;
    Ok(())
}

/// The raw body lines of the first `[section]` of an INI file (section names compare case-insensitively), without
/// the header and without the blank lines that separate it from the next section. `None` when the file or the section
/// does not exist; an empty list for a section with no lines. `encoding` as for [`set_ini_values`].
pub async fn read_ini_section(
    file: impl AsRef<Path>,
    section: &str,
    options: Option<ReadIniSectionOptions>,
) -> anyhow::Result<Option<Vec<String>>> {
    let options = options.unwrap_or_default();
    let f = read_text(file.as_ref(), "\r\n", options.encoding).await?;
    if f.original.is_none() {
        return Ok(None);
    }
    Ok(section_lines(&f.lines, section))
}

fn section_lines(lines: &[String], section: &str) -> Option<Vec<String>> {
    let (start, end) = ini_section_range(lines, section)?;
    Some(lines[start..insertion_point(lines, start, end)].to_vec())
}

/// [`read_ini_section`] on text already read (several sections of one file from a single read). `None` when the
/// section does not exist.
pub fn ini_section_of(text: &str, section: &str) -> Option<Vec<String>> {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if body.is_empty() {
        return None;
    }
    section_lines(&split_lines(strip_final_eol(body).unwrap_or(body)), section)
}

/// Replaces the whole body of the first `[section]` (case-insensitive; the header keeps the file's spelling) with
/// `lines`, or appends `[section]` with `lines` at the end of the file. Every other section, and the blank lines
/// after the replaced body, stay as they were. Creates the file (CRLF unless `eol` is 'lf'); an existing file keeps
/// its own line endings. A file whose content does not change is not rewritten. `encoding` as for
/// [`set_ini_values`].
pub async fn replace_ini_section(
    file: impl AsRef<Path>,
    section: &str,
    lines: &[String],
    options: Option<ReplaceIniSectionOptions>,
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let options = options.unwrap_or_default();
    let new_eol = if options.eol == Some(IniEol::Lf) {
        "\n"
    } else {
        "\r\n"
    };
    let mut f = read_text(file, new_eol, options.encoding).await?;
    match ini_section_range(&f.lines, section) {
        Some((start, end)) => {
            let body_end = insertion_point(&f.lines, start, end);
            f.lines.splice(start..body_end, lines.iter().cloned());
        }
        None => {
            let mut block = vec![format!("[{section}]")];
            block.extend(lines.iter().cloned());
            append_block(&mut f.lines, block);
        }
    }
    write_text(file, &f, options.encoding).await?;
    Ok(())
}
