//! Test archives built header by header (ustar / GNU / pax), so a test's archive is exactly what it says
//! (util/tar_tests.rs, peerparty/offline_release_tests.rs). Port of `src/main/util/tar.fixture.ts`.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TarEntry {
    pub name: String,
    /// The header's type flag (`type` in the TypeScript). Default '0', a regular file.
    pub type_: Option<char>,
    pub data: Option<Vec<u8>>,
    pub linkname: Option<String>,
    /// Header size field, when it must lie.
    pub size: Option<u64>,
    /// POSIX ustar magic (`ustar\0` + `00`) instead of GNU's (`ustar  \0`).
    pub posix: bool,
    pub prefix: Option<String>,
    pub bad_checksum: bool,
}

impl TarEntry {
    /// A regular file `name` holding `data`.
    pub fn file(name: &str, data: impl AsRef<[u8]>) -> Self {
        Self {
            name: name.to_string(),
            data: Some(data.as_ref().to_vec()),
            ..Default::default()
        }
    }

    /// An entry `name` of type `type_` with no data (a directory '5', a link '1' / '2', a device '3' / '4', ...).
    pub fn of_type(name: &str, type_: char) -> Self {
        Self {
            name: name.to_string(),
            type_: Some(type_),
            ..Default::default()
        }
    }
}

/// `Buffer.write`: the bytes at `offset`, cut at the end of the block.
fn write(block: &mut [u8], bytes: &[u8], offset: usize) {
    let n = bytes.len().min(block.len().saturating_sub(offset));
    block[offset..offset + n].copy_from_slice(&bytes[..n]);
}

/// `Buffer.write(text, offset, 'latin1')`: one byte per character.
fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

fn header(e: &TarEntry, size: u64) -> Vec<u8> {
    let mut h = vec![0u8; 512];
    let name: String = e.name.chars().take(100).collect();
    write(&mut h, name.as_bytes(), 0);
    write(&mut h, b"0000644\0", 100);
    write(&mut h, b"0000000\0", 108);
    write(&mut h, b"0000000\0", 116);
    write(&mut h, format!("{size:011o}\0").as_bytes(), 124);
    write(&mut h, b"00000000000\0", 136);
    write(&mut h, &[e.type_.unwrap_or('0') as u32 as u8], 156);
    if let Some(linkname) = &e.linkname {
        write(&mut h, linkname.as_bytes(), 157);
    }
    if e.posix {
        write(&mut h, &latin1("ustar\0"), 257);
        write(&mut h, &latin1("00"), 263);
    } else {
        write(&mut h, &latin1("ustar  \0"), 257);
    }
    if let Some(prefix) = &e.prefix {
        write(&mut h, prefix.as_bytes(), 345);
    }
    h[148..156].fill(0x20);
    let mut sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    if e.bad_checksum {
        sum += 1;
    }
    write(&mut h, format!("{sum:06o}\0 ").as_bytes(), 148);
    h
}

/// The archive of `entries`, with its end marker (two blocks of zeros) unless `end` is `false`.
pub fn tar(entries: &[TarEntry], end: impl Into<Option<bool>>) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        let data: &[u8] = e.data.as_deref().unwrap_or(&[]);
        out.extend_from_slice(&header(e, e.size.unwrap_or(data.len() as u64)));
        out.extend_from_slice(data);
        out.resize(out.len() + (512 - (data.len() % 512)) % 512, 0);
    }
    if end.into().unwrap_or(true) {
        out.resize(out.len() + 1024, 0);
    }
    out
}

/// A pax extended header's records (`<len> <key>=<value>\n`).
///
/// PORT-NOTE: the record length counts bytes, as the format says; the TypeScript counted UTF-16 units, the same
/// number for the ASCII records the tests write.
pub fn pax<K: AsRef<str>, V: AsRef<str>>(records: impl IntoIterator<Item = (K, V)>) -> String {
    records
        .into_iter()
        .map(|(k, v)| {
            let body = format!(" {}={}\n", k.as_ref(), v.as_ref());
            let mut len = body.len() + 1;
            while format!("{len}{body}").len() != len {
                len = format!("{len}{body}").len();
            }
            format!("{len}{body}")
        })
        .collect()
}
