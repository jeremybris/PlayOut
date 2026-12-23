//! A minimal zip reader (port of `src/main/util/zip.ts`): the central directory, one entry read into memory,
//! entries extracted to disk. Stored and deflated entries, optionally with traditional PKWARE encryption
//! (ZipCrypto, for a password-protected download); no zip64, AES or spanning (every archive PlayOut reads is under
//! 4 GB).

use std::io::SeekFrom;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};

use anyhow::{anyhow, bail};
use flate2::{Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::hash::CRC_TABLE;
use super::paths::lexical_normalize;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ZipEntry {
    /// The entry's path in the zip, '/'-separated as stored. Folders end with '/'.
    pub name: String,
    /// 0 = stored, 8 = deflate.
    pub method: u16,
    pub compressed_size: u64,
    pub size: u64,
    /// Where the entry's local header starts.
    pub local_offset: u64,
    /// General purpose flags (bit 0: encrypted; bit 3: sizes and CRC after the data).
    pub flags: u16,
    pub crc: u32,
    /// DOS modification time (ZipCrypto's check byte when bit 3 is set).
    pub mod_time: u16,
}

/// Extraction options: the zip's password when its entries are encrypted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZipOptions {
    pub password: Option<String>,
}

const EOCD: u32 = 0x0605_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const LOCAL: u32 = 0x0403_4b50;

fn u16_le(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_le(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// `handle.read(buffer, 0, length, position)`: `length` bytes from `position`, zeros where the file ends first.
async fn read_at(file: &mut File, position: u64, length: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; length];
    file.seek(SeekFrom::Start(position)).await?;
    let mut filled = 0;
    while filled < length {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(buf)
}

/// Every entry of the zip at `path`, in directory order. Fails when it is not a usable zip.
pub async fn list_zip(path: impl AsRef<Path>) -> anyhow::Result<Vec<ZipEntry>> {
    let mut handle = File::open(path.as_ref()).await?;
    let size = handle.metadata().await?.len();
    let tail_size = size.min(0xffff + 22);
    let tail = read_at(&mut handle, size - tail_size, tail_size as usize).await?;
    let eocd = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|i| tail.len() >= 22 && u32_le(&tail, *i) == EOCD)
        .ok_or_else(|| anyhow!("not a zip file"))?;
    let count = u16_le(&tail, eocd + 10);
    let dir_size = u64::from(u32_le(&tail, eocd + 12));
    let dir_offset = u64::from(u32_le(&tail, eocd + 16));
    if count == 0xffff || dir_offset == 0xffff_ffff || dir_offset + dir_size > size {
        bail!("zip64 or damaged zip directory");
    }
    let dir = read_at(&mut handle, dir_offset, dir_size as usize).await?;
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut n = 0u16;
    while n < count && at + 46 <= dir.len() {
        if u32_le(&dir, at) != CENTRAL {
            bail!("bad zip directory");
        }
        let flags = u16_le(&dir, at + 8);
        let name_length = usize::from(u16_le(&dir, at + 28));
        let extra_length = usize::from(u16_le(&dir, at + 30));
        let comment_length = usize::from(u16_le(&dir, at + 32));
        let raw = &dir[at + 46..(at + 46 + name_length).min(dir.len())];
        // Bit 11: UTF-8 names; otherwise CP437, whose ASCII range is all handler packages use.
        let name = if flags & 0x800 != 0 {
            String::from_utf8_lossy(raw).into_owned()
        } else {
            raw.iter().map(|b| char::from(*b)).collect()
        }
        .replace('\\', "/");
        out.push(ZipEntry {
            name,
            flags,
            crc: u32_le(&dir, at + 16),
            mod_time: u16_le(&dir, at + 12),
            method: u16_le(&dir, at + 10),
            compressed_size: u64::from(u32_le(&dir, at + 20)),
            size: u64::from(u32_le(&dir, at + 24)),
            local_offset: u64::from(u32_le(&dir, at + 42)),
        });
        at += 46 + name_length + extra_length + comment_length;
        n += 1;
    }
    Ok(out)
}

/// Where an entry's data starts (after its local header).
async fn data_offset(path: &Path, entry: &ZipEntry) -> anyhow::Result<u64> {
    let mut handle = File::open(path).await?;
    let local = read_at(&mut handle, entry.local_offset, 30).await?;
    if u32_le(&local, 0) != LOCAL {
        bail!("bad zip entry {}", entry.name);
    }
    Ok(entry.local_offset + 30 + u64::from(u16_le(&local, 26)) + u64::from(u16_le(&local, 28)))
}

fn check_method(entry: &ZipEntry, options: &ZipOptions) -> anyhow::Result<()> {
    if entry.method != 0 && entry.method != 8 {
        bail!("unsupported zip method {} ({})", entry.method, entry.name);
    }
    if entry.flags & 1 != 0 && options.password.is_none() {
        bail!("{} is encrypted and no password was given", entry.name);
    }
    Ok(())
}

// ---- ZipCrypto (APPNOTE.TXT 6.1) -----------------------------------------------------------------------------

fn crc_byte(crc: u32, byte: u8) -> u32 {
    CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
}

/// The three ZipCrypto keys, initialised from a password; decrypts byte by byte.
struct ZipCryptoKeys {
    k0: u32,
    k1: u32,
    k2: u32,
}

impl ZipCryptoKeys {
    fn new(password: &str) -> Self {
        let mut keys = Self {
            k0: 0x1234_5678,
            k1: 0x2345_6789,
            k2: 0x3456_7890,
        };
        // `Buffer.from(password, 'latin1')`: the low byte of each UTF-16 unit.
        for unit in password.encode_utf16() {
            keys.update(unit as u8);
        }
        keys
    }

    fn update(&mut self, byte: u8) {
        self.k0 = crc_byte(self.k0, byte);
        self.k1 = self
            .k1
            .wrapping_add(self.k0 & 0xff)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        self.k2 = crc_byte(self.k2, (self.k1 >> 24) as u8);
    }

    fn decrypt(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for byte in data {
            let temp = (self.k2 | 2) & 0xffff;
            let plain = byte ^ ((temp.wrapping_mul(temp ^ 1) >> 8) & 0xff) as u8;
            out.push(plain);
            self.update(plain);
        }
        out
    }
}

/// The byte the 12-byte encryption header must end with.
fn check_byte(entry: &ZipEntry) -> u8 {
    if entry.flags & 8 != 0 {
        (entry.mod_time >> 8) as u8
    } else {
        (entry.crc >> 24) as u8
    }
}

/// The decrypting step for an encrypted entry's data: the 12-byte encryption header is checked against the entry
/// (a wrong password fails at once) and dropped.
struct DecryptStream<'a> {
    entry: &'a ZipEntry,
    keys: ZipCryptoKeys,
    header: Option<Vec<u8>>,
}

impl<'a> DecryptStream<'a> {
    fn new(entry: &'a ZipEntry, password: &str) -> Self {
        Self {
            entry,
            keys: ZipCryptoKeys::new(password),
            header: Some(Vec::new()),
        }
    }

    fn transform(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<u8>> {
        let data = self.keys.decrypt(chunk);
        let Some(mut header) = self.header.take() else {
            return Ok(data);
        };
        header.extend_from_slice(&data);
        if header.len() < 12 {
            self.header = Some(header);
            return Ok(Vec::new());
        }
        if header[11] != check_byte(self.entry) {
            bail!("wrong password for {}", self.entry.name);
        }
        Ok(header.split_off(12))
    }
}

/// A raw-deflate stream, inflated chunk by chunk (`createInflateRaw`).
struct InflateRaw {
    inflater: Decompress,
    done: bool,
}

impl InflateRaw {
    fn new() -> Self {
        Self {
            inflater: Decompress::new(false),
            done: false,
        }
    }

    /// Inflates `input` into `out`. `max_output`: fail once the output would pass it (`maxOutputLength`).
    fn write(
        &mut self,
        mut input: &[u8],
        out: &mut Vec<u8>,
        max_output: Option<u64>,
    ) -> anyhow::Result<()> {
        let mut buf = vec![0u8; 64 * 1024];
        // Bytes after the end of the deflate stream are left unread, as zlib leaves them.
        while !self.done {
            let before_in = self.inflater.total_in();
            let before_out = self.inflater.total_out();
            let status = self
                .inflater
                .decompress(input, &mut buf, FlushDecompress::None)
                .map_err(|err| anyhow!("{err}"))?;
            let consumed = (self.inflater.total_in() - before_in) as usize;
            let produced = (self.inflater.total_out() - before_out) as usize;
            input = &input[consumed..];
            out.extend_from_slice(&buf[..produced]);
            if max_output.is_some_and(|max| out.len() as u64 > max) {
                bail!(
                    "Cannot create a Buffer larger than {} bytes",
                    max_output.unwrap_or(0)
                );
            }
            if status == Status::StreamEnd {
                self.done = true;
            } else if input.is_empty() && produced < buf.len() {
                // Everything given was read and the output had room: more input is needed.
                break;
            } else if consumed == 0 && produced == 0 {
                bail!("invalid deflate data");
            }
        }
        Ok(())
    }

    /// The end of the input: a stream that has not ended is cut short.
    fn finish(&self) -> anyhow::Result<()> {
        if !self.done {
            bail!("unexpected end of file");
        }
        Ok(())
    }
}

/// `inflateRawSync(data, { maxOutputLength })`.
fn inflate_raw_sync(data: &[u8], max_output: u64) -> anyhow::Result<Vec<u8>> {
    let mut inflate = InflateRaw::new();
    let mut out = Vec::new();
    inflate.write(data, &mut out, Some(max_output))?;
    inflate.finish()?;
    Ok(out)
}

/// One entry's bytes, in memory (for small entries: a handler script).
pub async fn read_zip_entry(
    path: impl AsRef<Path>,
    entry: &ZipEntry,
    options: ZipOptions,
) -> anyhow::Result<Vec<u8>> {
    let path = path.as_ref();
    check_method(entry, &options)?;
    let start = data_offset(path, entry).await?;
    let mut handle = File::open(path).await?;
    let data = read_at(&mut handle, start, usize::try_from(entry.compressed_size)?).await?;
    let mut plain = data;
    if entry.flags & 1 != 0 {
        let password = options.password.as_deref().unwrap_or("");
        let mut decrypted = ZipCryptoKeys::new(password).decrypt(&plain);
        if decrypted.get(11).copied() != Some(check_byte(entry)) {
            bail!("wrong password for {}", entry.name);
        }
        plain = decrypted.split_off(12);
    }
    if entry.method == 8 {
        inflate_raw_sync(&plain, entry.size + 1024)
    } else {
        Ok(plain)
    }
}

/// Whether `relative` (a zip entry path) stays inside its destination: no absolute paths, drive letters or '..'
/// (a "zip slip" entry would write anywhere on the disk). The path with the platform's separators, or `None`.
pub fn safe_entry_path(relative: &str) -> Option<String> {
    let clean = relative.replace('\\', "/");
    let mut chars = clean.chars();
    let drive_letter = matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    );
    if clean.is_empty() || clean.starts_with('/') || drive_letter {
        return None;
    }
    let parts: Vec<&str> = clean
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.iter().any(|p| {
        *p == ".."
            || p.chars()
                .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 32)
    }) {
        return None;
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(&MAIN_SEPARATOR.to_string()))
    }
}

/// Write one entry to `target` (its folders created), streaming. Entries whose stored size does not match are
/// rejected after writing (a damaged download).
pub async fn extract_zip_entry(
    path: impl AsRef<Path>,
    entry: &ZipEntry,
    target: impl AsRef<Path>,
    options: ZipOptions,
) -> anyhow::Result<()> {
    let (path, target) = (path.as_ref(), target.as_ref());
    check_method(entry, &options)?;
    let start = data_offset(path, entry).await?;
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if entry.compressed_size == 0 {
        tokio::fs::write(target, b"").await?;
        return Ok(());
    }
    let mut source = File::open(path).await?;
    source.seek(SeekFrom::Start(start)).await?;
    let mut sink = File::create(target).await?;
    let mut decrypt = (entry.flags & 1 != 0)
        .then(|| DecryptStream::new(entry, options.password.as_deref().unwrap_or("")));
    let mut inflate = (entry.method == 8).then(InflateRaw::new);
    let mut left = entry.compressed_size;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut inflated = Vec::new();
    let piped: anyhow::Result<()> = async {
        while left > 0 {
            let want = left.min(chunk.len() as u64) as usize;
            let n = source.read(&mut chunk[..want]).await?;
            if n == 0 {
                // The file ends before the entry does: what there is was all there was to read.
                break;
            }
            left -= n as u64;
            let decrypted;
            let mut data: &[u8] = &chunk[..n];
            if let Some(decrypt) = decrypt.as_mut() {
                decrypted = decrypt.transform(data)?;
                data = &decrypted;
            }
            if let Some(inflate) = inflate.as_mut() {
                inflated.clear();
                inflate.write(data, &mut inflated, None)?;
                data = &inflated;
            }
            sink.write_all(data).await?;
        }
        if let Some(inflate) = inflate.as_ref() {
            inflate.finish()?;
        }
        Ok(())
    }
    .await;
    // The file is closed (what was written is on disk) before the error, or the size, is looked at.
    let flushed = sink.flush().await;
    drop(sink);
    piped?;
    flushed?;
    let written = tokio::fs::metadata(target).await?.len();
    if written != entry.size {
        bail!(
            "{}: wrote {} bytes, expected {}",
            entry.name,
            written,
            entry.size
        );
    }
    Ok(())
}

/// Which path (relative to the destination) an entry is written to; `None` leaves it out.
pub type ZipMap<'a> = &'a (dyn Fn(&ZipEntry) -> Option<String> + Send + Sync);

/// Extract the entries `map` keeps into `dest_dir`: `map` returns the path (relative to `dest_dir`) to write an
/// entry to, or `None` to leave it out (no `map`: every entry, under its own name). Folder entries are skipped
/// (their files create them). Returns the files written.
pub async fn extract_zip(
    path: impl AsRef<Path>,
    dest_dir: impl AsRef<Path>,
    map: Option<ZipMap<'_>>,
    options: ZipOptions,
) -> anyhow::Result<Vec<PathBuf>> {
    let path = path.as_ref();
    let mut written = Vec::new();
    let root = lexical_normalize(dest_dir);
    for entry in list_zip(path).await? {
        if entry.name.ends_with('/') {
            continue;
        }
        let relative = match map {
            Some(map) => map(&entry),
            None => Some(entry.name.clone()),
        };
        let Some(relative) = relative else {
            continue;
        };
        let Some(safe) = safe_entry_path(&relative) else {
            bail!("unsafe path in zip: {}", entry.name);
        };
        let target = root.join(safe);
        extract_zip_entry(path, &entry, &target, options.clone()).await?;
        written.push(target);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use ::zip::write::SimpleFileOptions;
    use ::zip::CompressionMethod;

    fn build(dir: &Path) -> PathBuf {
        let file = dir.join("a.zip");
        let mut writer = ::zip::ZipWriter::new(std::fs::File::create(&file).unwrap());
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.add_directory("pkg/", stored).unwrap();
        writer.start_file("pkg/handler.js", deflated).unwrap();
        writer
            .write_all(&b"console.log('hi')\n".repeat(500))
            .unwrap();
        writer.start_file("pkg/stored.txt", stored).unwrap();
        writer.write_all(b"as it is").unwrap();
        writer.start_file("pkg/empty", stored).unwrap();
        writer.finish().unwrap();
        file
    }

    #[tokio::test]
    async fn lists_reads_and_extracts_stored_and_deflated_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let file = build(tmp.path());
        let entries = list_zip(&file).await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["pkg/", "pkg/handler.js", "pkg/stored.txt", "pkg/empty"]
        );
        assert_eq!(entries[1].method, 8);
        assert_eq!(entries[1].size, 9000);
        let script = read_zip_entry(&file, &entries[1], ZipOptions::default())
            .await
            .unwrap();
        assert_eq!(script, b"console.log('hi')\n".repeat(500));
        let stored = read_zip_entry(&file, &entries[2], ZipOptions::default())
            .await
            .unwrap();
        assert_eq!(stored, b"as it is");

        let dest = tmp.path().join("out");
        let keep = |e: &ZipEntry| e.name.strip_prefix("pkg/").map(str::to_string);
        let written = extract_zip(&file, &dest, Some(&keep), ZipOptions::default())
            .await
            .unwrap();
        assert_eq!(
            written,
            vec![
                dest.join("handler.js"),
                dest.join("stored.txt"),
                dest.join("empty")
            ]
        );
        assert_eq!(
            std::fs::read(dest.join("handler.js")).unwrap(),
            b"console.log('hi')\n".repeat(500)
        );
        assert_eq!(std::fs::read(dest.join("stored.txt")).unwrap(), b"as it is");
        assert_eq!(std::fs::read(dest.join("empty")).unwrap(), b"");

        // A stored size that the data does not have: a damaged download.
        let mut lying = entries[2].clone();
        lying.size += 1;
        let err = extract_zip_entry(&file, &lying, dest.join("x"), ZipOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("wrote 8 bytes, expected 9"));
        let unsafe_map = |_: &ZipEntry| Some("../evil".to_string());
        let err = extract_zip(&file, &dest, Some(&unsafe_map), ZipOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unsafe path in zip"));
    }

    #[tokio::test]
    async fn fails_on_a_file_that_is_no_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("plain.zip");
        std::fs::write(&file, b"not a zip").unwrap();
        assert_eq!(
            list_zip(&file).await.unwrap_err().to_string(),
            "not a zip file"
        );
    }

    #[test]
    fn keeps_entry_paths_inside_their_destination() {
        let sep = MAIN_SEPARATOR;
        assert_eq!(
            safe_entry_path("a/./b\\c.txt"),
            Some(format!("a{sep}b{sep}c.txt"))
        );
        assert_eq!(safe_entry_path("../a"), None);
        assert_eq!(safe_entry_path("a/../../b"), None);
        assert_eq!(safe_entry_path("/etc/passwd"), None);
        assert_eq!(safe_entry_path("C:\\x"), None);
        assert_eq!(safe_entry_path("a/b?.txt"), None);
        assert_eq!(safe_entry_path("a/\u{1}b"), None);
        assert_eq!(safe_entry_path(""), None);
        assert_eq!(safe_entry_path("./"), None);
    }

    /// ZipCrypto, the other way round (APPNOTE 6.1.5): each byte is encrypted, then the keys take the plain byte.
    fn encrypt(password: &str, plain: &[u8]) -> Vec<u8> {
        let mut keys = ZipCryptoKeys::new(password);
        plain
            .iter()
            .map(|byte| {
                let temp = (keys.k2 | 2) & 0xffff;
                let cipher = byte ^ ((temp.wrapping_mul(temp ^ 1) >> 8) & 0xff) as u8;
                keys.update(*byte);
                cipher
            })
            .collect()
    }

    #[tokio::test]
    async fn decrypts_a_zipcrypto_entry_and_refuses_a_wrong_password() {
        let tmp = tempfile::tempdir().unwrap();
        let content = b"secret handler";
        let crc = crate::util::hash::crc32_update(0, content);
        // The 12-byte encryption header ends with the CRC's high byte.
        let mut plain = vec![7u8; 11];
        plain.push((crc >> 24) as u8);
        plain.extend_from_slice(content);
        let data = encrypt("pässword", &plain);
        // One stored, encrypted entry: local header, data, central directory, end record.
        let name = b"s.txt";
        let mut zip = Vec::new();
        zip.extend_from_slice(&LOCAL.to_le_bytes());
        zip.extend_from_slice(&[20, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&[0, 0]);
        zip.extend_from_slice(name);
        zip.extend_from_slice(&data);
        let dir_offset = zip.len() as u32;
        zip.extend_from_slice(&CENTRAL.to_le_bytes());
        zip.extend_from_slice(&[20, 0, 20, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&[0u8; 12]);
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let dir_size = zip.len() as u32 - dir_offset;
        zip.extend_from_slice(&EOCD.to_le_bytes());
        zip.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
        zip.extend_from_slice(&dir_size.to_le_bytes());
        zip.extend_from_slice(&dir_offset.to_le_bytes());
        zip.extend_from_slice(&[0, 0]);
        let file = tmp.path().join("locked.zip");
        std::fs::write(&file, zip).unwrap();

        let entries = list_zip(&file).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].flags & 1, 1);
        let right = ZipOptions {
            password: Some("pässword".into()),
        };
        let wrong = ZipOptions {
            password: Some("nope".into()),
        };
        assert_eq!(
            read_zip_entry(&file, &entries[0], right.clone())
                .await
                .unwrap(),
            content
        );
        let target = tmp.path().join("s.txt");
        extract_zip_entry(&file, &entries[0], &target, right)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), content);
        let err = read_zip_entry(&file, &entries[0], ZipOptions::default())
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("encrypted and no password was given"));
        // One wrong password in 256 passes the check byte; this one does not.
        if let Err(err) = read_zip_entry(&file, &entries[0], wrong).await {
            assert_eq!(err.to_string(), "wrong password for s.txt");
        }
    }
}
