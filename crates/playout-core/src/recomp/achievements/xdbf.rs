//! The Xbox 360 title data block (XDBF): the resource in a game's executable that lists its achievements (the XACH
//! table) and their texts (XSTR string tables, one per language). Read from the format's public description; all
//! values are big-endian.

use std::collections::HashMap;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// One achievement as the game defines it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct XdbfAchievement {
    pub id: i64,
    pub name: String,
    pub description: String,
    /// The text shown while it is locked (may be '').
    pub unachieved: String,
    pub gamerscore: i64,
    pub flags: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct XdbfInfo {
    pub achievements: Vec<XdbfAchievement>,
}

const MAGIC_XDBF: u32 = 0x58444246;
const MAGIC_XACH: u32 = 0x58414348;
const MAGIC_XSTC: u32 = 0x58535443;
const MAGIC_XSTR: u32 = 0x58535452;
const SECTION_METADATA: u16 = 1;
const SECTION_STRINGS: u16 = 3;
const HEADER: usize = 24;
const ENTRY: usize = 18;
const FREE_ENTRY: usize = 8;
const ACH_ENTRY: usize = 0x24;
/// The Xbox 360's language numbers of PlayOut's UI languages (its string tables are keyed by them), in the
/// TypeScript record's order.
pub const XLANGUAGE: &[(&str, u32)] = &[("en", 1), ("es", 5)];
const ENGLISH: u32 = 1;
/// XACH flags: the achievement's details show while it is locked (otherwise it is a secret one).
pub const XACH_SHOW_UNACHIEVED: i64 = 0x8;

/// `XLANGUAGE[code]`: the Xbox 360's number of UI language `code`.
pub fn xlanguage(code: &str) -> Option<u32> {
    XLANGUAGE
        .iter()
        .find(|(lang, _)| *lang == code)
        .map(|(_, number)| *number)
}

// The callers check the bounds first.
fn be16(buf: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([buf[at], buf[at + 1]])
}

fn be32(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn be64(buf: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buf[at..at + 8]);
    u64::from_be_bytes(bytes)
}

/// The sections of an XDBF block, by (section, id), in the table's order.
fn sections(buf: &[u8]) -> Option<IndexMap<(u16, u64), &[u8]>> {
    if buf.len() < HEADER || be32(buf, 0) != MAGIC_XDBF {
        return None;
    }
    let table_length = be32(buf, 8) as usize;
    let used = be32(buf, 12) as usize;
    let free_length = be32(buf, 16) as usize;
    if used > table_length || table_length > 100_000 || free_length > 100_000 {
        return None;
    }
    let base = HEADER + table_length * ENTRY + free_length * FREE_ENTRY;
    if base > buf.len() {
        return None;
    }
    let mut out = IndexMap::new();
    for i in 0..used {
        let at = HEADER + i * ENTRY;
        let section = be16(buf, at);
        let id = be64(buf, at + 2);
        let offset = be32(buf, at + 10) as usize;
        let size = be32(buf, at + 14) as usize;
        let start = base + offset;
        if start + size > buf.len() {
            continue;
        }
        out.insert((section, id), &buf[start..start + size]);
    }
    Some(out)
}

/// An XSTR string table as id -> text.
fn string_table(data: Option<&[u8]>) -> HashMap<u16, String> {
    let mut out = HashMap::new();
    let Some(data) = data else {
        return out;
    };
    if data.len() < 14 || be32(data, 0) != MAGIC_XSTR {
        return out;
    }
    let count = be16(data, 12) as usize;
    let mut p = 14usize;
    let mut i = 0usize;
    while i < count && p + 4 <= data.len() {
        let id = be16(data, p);
        let length = be16(data, p + 2) as usize;
        p += 4;
        if p + length > data.len() {
            break;
        }
        out.insert(
            id,
            String::from_utf8_lossy(&data[p..p + length]).into_owned(),
        );
        p += length;
        i += 1;
    }
    out
}

/// The achievements in an XDBF block, with texts in `language` (an Xbox 360 language number, XLANGUAGE; default
/// English) when the game has them, else in English, else in its default language (else any language it has). `None`
/// when the block is not XDBF or has no achievement table.
pub fn parse_xdbf(buf: &[u8], language: Option<u32>) -> Option<XdbfInfo> {
    let language = language.unwrap_or(ENGLISH);
    let all = sections(buf)?;
    let xach = *all.get(&(SECTION_METADATA, MAGIC_XACH as u64))?;
    if xach.len() < 14 || be32(xach, 0) != MAGIC_XACH {
        return None;
    }
    let xstc = all.get(&(SECTION_METADATA, MAGIC_XSTC as u64)).copied();
    let default_language = match xstc {
        Some(xstc) if xstc.len() >= 16 && be32(xstc, 0) == MAGIC_XSTC => Some(be32(xstc, 12)),
        _ => None,
    };
    let table_key = [Some(language), Some(ENGLISH), default_language]
        .into_iter()
        .flatten()
        .map(|lang| (SECTION_STRINGS, lang as u64))
        .find(|k| all.contains_key(k))
        .or_else(|| all.keys().find(|k| k.0 == SECTION_STRINGS).copied());
    let strings = string_table(table_key.and_then(|k| all.get(&k).copied()));
    let text = |at: usize| -> String { strings.get(&be16(xach, at)).cloned().unwrap_or_default() };
    let count = be16(xach, 12) as usize;
    let mut achievements = Vec::new();
    for i in 0..count {
        let at = 14 + i * ACH_ENTRY;
        if at + ACH_ENTRY > xach.len() {
            break;
        }
        achievements.push(XdbfAchievement {
            id: be16(xach, at) as i64,
            name: text(at + 2),
            description: text(at + 4),
            unachieved: text(at + 6),
            gamerscore: be16(xach, at + 12) as i64,
            flags: be32(xach, at + 16) as i64,
        });
    }
    Some(XdbfInfo { achievements })
}
