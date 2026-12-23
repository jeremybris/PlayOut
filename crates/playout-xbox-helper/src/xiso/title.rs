//! The game an image holds, read from its executable: the certificate of an Xbox `default.xbe`, or the
//! execution info of an Xbox 360 `default.xex` with the title's name from its embedded XDBF resource
//! (XISOSharp's `GetTitleInfo` / `XexDbdf`).

use std::collections::HashMap;
use std::io::Read;

use super::reader::{DirEntry, Xiso};
use super::*;
use crate::error::Result;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TitleKind {
    Xbe,
    Xex,
}

#[derive(Clone, Debug)]
pub struct TitleInfo {
    pub kind: TitleKind,
    pub title_id: u32,
    pub title_name: String,
}

impl TitleInfo {
    pub fn title_id_hex(&self) -> String {
        format!("0x{:08X}", self.title_id)
    }
}

/// How much of an executable's start is read for its headers.
const HEADER_READ_CAP: usize = 0x8000;

/// The title of the image: `default.xbe`, then `default.xex`, then `default_mp.xbe`.
pub fn get_title_info(xiso: &mut Xiso) -> Result<Option<TitleInfo>> {
    let root = xiso.root()?;
    for candidate in ["default.xbe", "default.xex", "default_mp.xbe"] {
        let Some(entry) = root.iter().find(|e| !e.is_directory && e.name.eq_ignore_ascii_case(candidate)) else {
            continue;
        };
        let found = if candidate.ends_with(".xex") { xex_title(xiso, entry)? } else { xbe_title(xiso, entry)? };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

fn xbe_title(xiso: &mut Xiso, entry: &DirEntry) -> Result<Option<TitleInfo>> {
    if entry.size < 0x12C {
        return Ok(None);
    }
    let header = xiso.read_file_start(entry, HEADER_READ_CAP)?;
    Ok(parse_xbe(&header))
}

/// The title id and name of an XBE certificate.
pub fn parse_xbe(header: &[u8]) -> Option<TitleInfo> {
    if header.len() < 0x12C || &header[..4] != b"XBEH" {
        return None;
    }
    let base = le32(header, 0x104);
    let certificate = le32(header, 0x118).checked_sub(base)? as usize;
    if certificate.checked_add(0x1D0)? > header.len() || le32(header, certificate) != 0x1D0 {
        return None;
    }
    let title_id = le32(header, certificate + 8);
    let units: Vec<u16> = header[certificate + 0x0C..certificate + 0x0C + 80]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    Some(TitleInfo { kind: TitleKind::Xbe, title_id, title_name: String::from_utf16_lossy(&units) })
}

/// What the XEX header says about the executable.
struct XexInfo {
    title_id: u32,
    load_address: u32,
}

fn parse_xex_header(header: &[u8]) -> Option<XexInfo> {
    if header.len() < 0x18 || &header[..4] != b"XEX2" {
        return None;
    }
    let security = be32(header, 0x10) as usize;
    let count = be32(header, 0x14) as usize;
    if count > 64 || 0x18 + count * 8 > header.len() {
        return None;
    }
    let mut execution = 0usize;
    for i in 0..count {
        if be32(header, 0x18 + i * 8) == 0x0004_0006 {
            execution = be32(header, 0x18 + i * 8 + 4) as usize;
        }
    }
    let load_address = if security + 0x180 <= header.len() { be32(header, security + 0x110) } else { 0 };
    let title_id = if execution != 0 && execution + 0x18 <= header.len() { be32(header, execution + 0x0C) } else { 0 };
    Some(XexInfo { title_id, load_address })
}

fn xex_title(xiso: &mut Xiso, entry: &DirEntry) -> Result<Option<TitleInfo>> {
    if entry.size < 0x18 {
        return Ok(None);
    }
    let header = xiso.read_file_start(entry, HEADER_READ_CAP)?;
    let Some(info) = parse_xex_header(&header) else { return Ok(None) };
    let start = xiso.file_offset(entry);
    // A resource that cannot be read (the executable is usually encrypted) just leaves the name empty.
    let name = read_xdbf_title(&mut xiso.image, start, entry.size as u64, &header, &info).unwrap_or_default();
    Ok(Some(TitleInfo { kind: TitleKind::Xex, title_id: info.title_id, title_name: name }))
}

const HEADER_SECTION_TABLE_KEY: u32 = 0x0000_02FF;
const XSRC_ENTRY_ID: u32 = 0x5853_5243;
const MAX_HEADER_SECTION_COUNT: u64 = 4096;
const MAX_SECTION_BYTES: u64 = 16 << 20;
const MAX_XDBF_ENTRIES: u64 = 65536;
const MAX_XSTR_ENTRIES: usize = 4096;
const MAX_XSRC_BYTES: usize = 16 << 20;

fn read_at(image: &mut Image, offset: u64, length: u64) -> Option<Vec<u8>> {
    if offset.checked_add(length)? > image.len() {
        return None;
    }
    let mut data = vec![0u8; length as usize];
    image.read_exact_at(offset, &mut data).ok()?;
    Some(data)
}

/// The title's name from the XDBF resource the XEX header's section table points at.
fn read_xdbf_title(image: &mut Image, xex_start: u64, xex_size: u64, header: &[u8], info: &XexInfo) -> Option<String> {
    let count = be32(header, 0x14) as usize;
    let mut table_offset = 0u64;
    for i in 0..count {
        if be32(header, 0x18 + i * 8) == HEADER_SECTION_TABLE_KEY {
            table_offset = be32(header, 0x18 + i * 8 + 4) as u64;
            break;
        }
    }
    if table_offset == 0 || table_offset + 4 > xex_size {
        return None;
    }
    let table_size = be32(&read_at(image, xex_start + table_offset, 4)?, 0) as u64;
    if table_size == 0 || table_size % 16 != 0 || table_size > MAX_HEADER_SECTION_COUNT * 16 {
        return None;
    }
    let table_start = xex_start + table_offset + 4;
    if table_start + table_size > xex_start + xex_size {
        return None;
    }
    let table = read_at(image, table_start, table_size)?;
    for section in table.chunks_exact(16) {
        let name_length = section[..8].iter().position(|&b| b == 0).unwrap_or(8);
        let name = latin1_to_string(&section[..name_length]);
        let matches = name.eq_ignore_ascii_case("XDBF")
            || u32::from_str_radix(&name, 16).map(|id| id == info.title_id).unwrap_or(false);
        if !matches {
            continue;
        }
        let address = be32(section, 8) as i64;
        let size = be32(section, 12) as u64;
        if size == 0 || size > MAX_SECTION_BYTES {
            continue;
        }
        let mut looks_like_xdbf = |offset: i64| -> bool {
            offset >= 0
                && (offset as u64) + 4 <= xex_size
                && read_at(image, xex_start + offset as u64, 4).is_some_and(|magic| magic == b"XDBF")
        };
        let mut offset = address - info.load_address as i64;
        if !looks_like_xdbf(offset) {
            offset = address;
            if !looks_like_xdbf(offset) {
                continue;
            }
        }
        let length = size.min(xex_size - offset as u64);
        let Some(blob) = read_at(image, xex_start + offset as u64, length) else { continue };
        if let Some(title) = parse_xdbf(&blob) {
            return Some(title);
        }
    }
    None
}

/// The title name of an XDBF blob ("" when it holds none); `None` when it is not one.
fn parse_xdbf(data: &[u8]) -> Option<String> {
    if data.len() < 24 || &data[..4] != b"XDBF" {
        return None;
    }
    let entry_table = be32(data, 0x08) as u64;
    let entry_count = be32(data, 0x0C) as u64;
    let free_table = be32(data, 0x10) as u64;
    if entry_table > MAX_XDBF_ENTRIES || entry_count > entry_table || free_table > MAX_XDBF_ENTRIES {
        return None;
    }
    let base = (24 + entry_table * 18 + free_table * 8) as usize;
    if base > data.len() {
        return None;
    }
    let mut title: Option<String> = None;
    for i in 0..entry_count as usize {
        let at = 24 + i * 18;
        if at + 18 > data.len() {
            break;
        }
        let kind = be16(data, at);
        let (id1, id2) = (be32(data, at + 2), be32(data, at + 6));
        let (offset, length) = (be32(data, at + 0x0A) as usize, be32(data, at + 0x0E) as usize);
        if length == 0 {
            continue;
        }
        let Some(entry) = base.checked_add(offset).and_then(|start| data.get(start..start.checked_add(length)?)) else {
            continue;
        };
        if kind == 3 && id1 == 0 && id2 == 1 {
            if let Some(name) = parse_xstr(entry).and_then(|mut strings| strings.remove(&0x8000)) {
                title = Some(name);
            }
        } else if kind == 1 && id1 == 0 && id2 == XSRC_ENTRY_ID {
            if let Some(name) = parse_xsrc(entry) {
                if !name.is_empty() {
                    title = Some(name);
                }
            }
        }
    }
    Some(title.unwrap_or_default())
}

/// The string table of an XDBF: id -> text.
fn parse_xstr(data: &[u8]) -> Option<HashMap<u16, String>> {
    if data.len() < 14 || &data[..4] != b"XSTR" {
        return None;
    }
    let count = be16(data, 12) as usize;
    if count > MAX_XSTR_ENTRIES {
        return None;
    }
    let mut strings = HashMap::new();
    let mut at = 14;
    for _ in 0..count {
        if at + 4 > data.len() {
            break;
        }
        let (id, length) = (be16(data, at), be16(data, at + 2) as usize);
        at += 4;
        if at + length > data.len() {
            break;
        }
        let text = String::from_utf8_lossy(&data[at..at + length]);
        strings.insert(id, text.trim_end_matches('\0').to_string());
        at += length;
    }
    Some(strings)
}

/// The title name in the game configuration XML an XSRC entry carries compressed; `None` when the entry
/// cannot be read, "" when the XML names no title.
fn parse_xsrc(data: &[u8]) -> Option<String> {
    if data.len() < 24 || &data[..4] != b"XSRC" {
        return None;
    }
    let name_length = be32(data, 12) as usize;
    if name_length > 1024 || 16 + name_length + 8 > data.len() {
        return None;
    }
    let mut body = 16 + name_length;
    let unpacked = be32(data, body) as usize;
    let packed = be32(data, body + 4) as usize;
    body += 8;
    if packed == 0 || packed > data.len() - body || unpacked == 0 || unpacked > MAX_XSRC_BYTES {
        return None;
    }
    let xml = decompress(&data[body..body + packed])?;
    xsrc_title(&xml)
}

/// The data as gzip, zlib or raw DEFLATE, whichever it is.
fn decompress(packed: &[u8]) -> Option<Vec<u8>> {
    fn drain(mut decoder: impl Read) -> std::result::Result<Vec<u8>, ()> {
        let mut out = Vec::new();
        let mut chunk = vec![0u8; 81920];
        loop {
            let n = decoder.read(&mut chunk).map_err(|_| ())?;
            if n == 0 {
                return Ok(out);
            }
            if out.len() + n > MAX_XSRC_BYTES {
                return Err(());
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }
    let attempts: [Box<dyn Fn() -> std::result::Result<Vec<u8>, ()> + '_>; 3] = [
        Box::new(|| drain(flate2::read::GzDecoder::new(packed))),
        Box::new(|| drain(flate2::read::ZlibDecoder::new(packed))),
        Box::new(|| drain(flate2::read::DeflateDecoder::new(packed))),
    ];
    for attempt in attempts {
        if let Ok(out) = attempt() {
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

fn local_name(name: &[u8]) -> &[u8] {
    name.rsplit(|&b| b == b':').next().unwrap_or(name)
}

fn attribute(element: &quick_xml::events::BytesStart<'_>, wanted: &str) -> Option<String> {
    element.attributes().flatten().find_map(|a| {
        if local_name(a.key.as_ref()).eq_ignore_ascii_case(wanted.as_bytes()) {
            a.unescape_value().ok().map(|v| v.into_owned())
        } else {
            None
        }
    })
}

/// The title in the configuration XML: the localized string 32768 (its en-US translation, else its first
/// one), else the `titleName` of the `GameConfigProject` element.
fn xsrc_title(xml: &[u8]) -> Option<String> {
    use quick_xml::events::Event;

    let text = if xml.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = xml[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else if xml.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = xml[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(xml).into_owned()
    };
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);

    let mut reader = quick_xml::Reader::from_str(text);
    let mut localized: HashMap<String, String> = HashMap::new();
    let mut config_title: Option<String> = None;
    let mut seen_config = false;
    // The localized string being read: (id, en-US text, first text), and the translation inside it.
    let mut string: Option<(String, Option<String>, Option<String>)> = None;
    let mut translation: Option<(bool, String, usize)> = None;
    let mut depth = 0usize;
    loop {
        let event = reader.read_event().ok()?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(event, Event::Empty(_));
                let name = e.name();
                let local = local_name(name.as_ref());
                if local == b"GameConfigProject" && !seen_config {
                    seen_config = true;
                    config_title = attribute(e, "titleName");
                }
                if let Some((_, _, level)) = &translation {
                    let _ = level; // nested markup inside a translation only contributes its text
                } else if local == b"LocalizedString" {
                    if let Some(id) = attribute(e, "id") {
                        if is_empty {
                            localized.insert(id.to_lowercase(), String::new());
                        } else {
                            string = Some((id, None, None));
                        }
                    }
                } else if local == b"Translation" && string.is_some() {
                    let english = attribute(e, "locale").is_some_and(|l| l.eq_ignore_ascii_case("en-US"));
                    if is_empty {
                        finish_translation(&mut string, english, String::new());
                    } else {
                        translation = Some((english, String::new(), depth));
                    }
                }
                if !is_empty {
                    depth += 1;
                }
            }
            Event::Text(ref t) => {
                if let Some((_, buffer, _)) = &mut translation {
                    buffer.push_str(&t.unescape().ok()?);
                }
            }
            Event::CData(ref t) => {
                if let Some((_, buffer, _)) = &mut translation {
                    buffer.push_str(&String::from_utf8_lossy(t));
                }
            }
            Event::End(ref e) => {
                depth = depth.saturating_sub(1);
                let name = e.name();
                let local = local_name(name.as_ref());
                if translation.as_ref().is_some_and(|(_, _, level)| *level == depth) {
                    if let Some((english, value, _)) = translation.take() {
                        finish_translation(&mut string, english, value.trim().to_string());
                    }
                } else if translation.is_none() && local == b"LocalizedString" {
                    if let Some((id, english, first)) = string.take() {
                        localized.insert(id.to_lowercase(), english.or(first).unwrap_or_default());
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let mut title = localized.get("32768").cloned();
    if title.as_deref().map_or(true, str::is_empty) {
        title = config_title;
    }
    Some(title.unwrap_or_default())
}

/// A translation of the localized string being read: the en-US one wins, the first one is the fallback.
fn finish_translation(string: &mut Option<(String, Option<String>, Option<String>)>, english: bool, value: String) {
    if let Some((_, english_text, first)) = string {
        if english_text.is_some() {
            return; // the en-US translation ends the search
        }
        if first.is_none() {
            *first = Some(value.clone());
        }
        if english {
            *english_text = Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_xbe_certificate() {
        let mut xbe = vec![0u8; 0x400];
        xbe[..4].copy_from_slice(b"XBEH");
        xbe[0x104..0x108].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        xbe[0x118..0x11C].copy_from_slice(&0x0001_0178u32.to_le_bytes());
        xbe[0x178..0x17C].copy_from_slice(&0x1D0u32.to_le_bytes());
        xbe[0x180..0x184].copy_from_slice(&0x4D53_0004u32.to_le_bytes());
        for (i, unit) in "Halo".encode_utf16().enumerate() {
            xbe[0x184 + i * 2..0x186 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
        let title = parse_xbe(&xbe);
        assert_eq!(title.as_ref().map(|t| t.title_id_hex()), Some("0x4D530004".to_string()));
        assert_eq!(title.map(|t| t.title_name), Some("Halo".to_string()));
        assert!(parse_xbe(&xbe[..0x100]).is_none());
    }

    #[test]
    fn reads_the_title_of_a_game_configuration() {
        let xml = br#"<?xml version="1.0"?><XboxLiveSubmissionProject><GameConfigProject titleName="Fallback">
            <LocalizedStrings><LocalizedString id="32768"><Translation locale="de-DE">Spiel</Translation>
            <Translation locale="en-US"> Game &amp; Co </Translation></LocalizedString></LocalizedStrings>
            </GameConfigProject></XboxLiveSubmissionProject>"#;
        assert_eq!(xsrc_title(xml), Some("Game & Co".to_string()));
        let bare = br#"<GameConfigProject titleName="Fallback"><LocalizedStrings/></GameConfigProject>"#;
        assert_eq!(xsrc_title(bare), Some("Fallback".to_string()));
    }

    #[test]
    fn reads_the_string_table_of_an_xdbf() {
        let mut xstr = b"XSTR".to_vec();
        xstr.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
        xstr.extend_from_slice(&1u16.to_be_bytes());
        xstr.extend_from_slice(&0x8000u16.to_be_bytes());
        xstr.extend_from_slice(&5u16.to_be_bytes());
        xstr.extend_from_slice(b"Title");
        let mut xdbf = b"XDBF".to_vec();
        xdbf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        xdbf.extend_from_slice(&1u32.to_be_bytes()); // entry table length
        xdbf.extend_from_slice(&1u32.to_be_bytes()); // entries
        xdbf.extend_from_slice(&0u32.to_be_bytes()); // free table length
        xdbf.extend_from_slice(&0u32.to_be_bytes());
        xdbf.extend_from_slice(&3u16.to_be_bytes());
        xdbf.extend_from_slice(&0u32.to_be_bytes());
        xdbf.extend_from_slice(&1u32.to_be_bytes());
        xdbf.extend_from_slice(&0u32.to_be_bytes());
        xdbf.extend_from_slice(&(xstr.len() as u32).to_be_bytes());
        xdbf.extend_from_slice(&xstr);
        assert_eq!(parse_xdbf(&xdbf), Some("Title".to_string()));
    }
}
