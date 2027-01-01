use std::path::Path;

fn u16_le(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

fn u32_le(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])).ok()
}

/// `buffer.toString('latin1')`: one character per byte.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// What JS `String.prototype.trim` removes (WhiteSpace and LineTerminator): Rust's `trim` plus U+FEFF, minus
/// U+0085.
fn is_js_whitespace(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}')
}

/// The bytes of a PARAM.SFO's (the PS3's game info file) value of `key`; None when absent.
fn sfo_value<'a>(data: &'a [u8], key: &str) -> Option<&'a [u8]> {
    if data.len() < 20 || data[..4] != [0x00, 0x50, 0x53, 0x46] {
        return None;
    }
    let key_table = u32_le(data, 8)?;
    let data_table = u32_le(data, 12)?;
    let count = u32_le(data, 16)?;
    let mut i = 0usize;
    while i < count && 20 + i * 16 + 16 <= data.len() {
        let at = 20 + i * 16;
        i += 1;
        let key_start = key_table.checked_add(u16_le(data, at)?)?;
        if key_start >= data.len() {
            return None;
        }
        let key_end = key_start + data[key_start..].iter().position(|b| *b == 0)?;
        if latin1(&data[key_start..key_end]) != key {
            continue;
        }
        let len = u32_le(data, at + 4)?;
        let start = data_table.checked_add(u32_le(data, at + 12)?)?;
        let end = start.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        return Some(&data[start..end]);
    }
    None
}

/// A text value of a PARAM.SFO by key (TITLE_ID, APP_VER, ...); None when absent.
pub fn sfo_string(data: &[u8], key: &str) -> Option<String> {
    let text = latin1(sfo_value(data, key)?);
    Some(
        text.trim_end_matches('\0')
            .trim_matches(is_js_whitespace)
            .to_string(),
    )
}

/// The game's name in a PARAM.SFO (TITLE, which is UTF-8 and may be on several lines), on one line; None when it has
/// none.
pub fn sfo_title(data: &[u8]) -> Option<String> {
    let value = sfo_value(data, "TITLE")?;
    let text = value.split(|b| *b == 0).next().unwrap_or_default();
    let title = String::from_utf8_lossy(text)
        .split(|c: char| is_js_whitespace(c) || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then_some(title)
}

/// A PARAM.SFO file's value of `key` (64 KB at most); None when unreadable or absent.
pub async fn sfo_file_string(path: impl AsRef<Path>, key: &str) -> Option<String> {
    let data = read_small(path, 64 * 1024).await?;
    sfo_string(&data, key)
}

/// A file of at most `max` bytes, read whole; None when larger, absent or unreadable.
pub async fn read_small(path: impl AsRef<Path>, max: u64) -> Option<Vec<u8>> {
    let path = path.as_ref();
    let st = tokio::fs::metadata(path).await.ok()?;
    if !st.is_file() || st.len() > max {
        return None;
    }
    tokio::fs::read(path).await.ok()
}
