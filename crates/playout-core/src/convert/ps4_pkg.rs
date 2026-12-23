//! PS4 packages (.pkg) unpacked into a game folder, as PS4PKGTool's "Full Extract" does: the game's files from the
//! package's file system image, with the package's own sce_sys files (param.sfo, icon0.png, trophies…) in `sce_sys`.
//! This is PlayOut's own reader of the format (no other program runs). Only fake packages (fPKG, made by homebrew and
//! backup tools) can be opened: their image key is locked with publicly known keys, where a retail package's is locked
//! with Sony's.
//!
//! The layout, in short:
//! - The package header (big-endian) points at the entry table (sce_sys files and keys) and at the PFS image.
//! - Entry 0x10 holds seven RSA-locked keys; the fourth (DK3), opened with the package-derived-key-3 key, unlocks the
//!   image key (entry 0x20, AES-CBC with SHA-256(entry record + DK3)), which the fake key then opens: the EKPFS.
//! - The outer PFS (little-endian) is AES-XTS encrypted in 0x1000-byte sectors after its first 0x10000 bytes, with keys
//!   made from the EKPFS and the image's seed (HMAC-SHA256). Inside it, pfs_image.dat is a PFSC image: the inner PFS
//!   in 0x10000-byte blocks, each zlib-compressed or stored, listed by a table of offsets.
//! - The inner PFS holds the game: inodes from block 1, directories as dirent lists, files in contiguous blocks.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use flate2::{Decompress, FlushDecompress, Status};
use hmac::{Hmac, Mac};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use playout_shared::translate_vars;

use super::ps4_keys::{RsaKey, FAKE_KEY, PKG_DERIVED_KEY3};
use crate::i18n::t_main;
use crate::util::paths::lexical_normalize;
use crate::util::real_fs::{rm, RmOptions};

pub const PKG_MAGIC: u32 = 0x7f43_4e54;
const PFS_MAGIC: u64 = 20_130_315;
/// "PFSC", little-endian.
const PFSC_MAGIC: u32 = 0x4353_4650;
const SECTOR: usize = 0x1000;
/// The outer image's first 16 sectors (its header) are not encrypted.
const CLEAR_SECTORS: u64 = 16;
const ENTRY_SIZE: usize = 32;

const ENTRY_KEYS: u32 = 0x10;
const IMAGE_KEY: u32 = 0x20;
const ENTRY_NAMES: u32 = 0x200;
/// Entries below this are the package's own bookkeeping (digests, keys, names), not sce_sys files.
const FIRST_SCE_SYS: u32 = 0x400;

const DIRENT_FILE: u32 = 2;
const DIRENT_DIR: u32 = 3;

/// The sce_sys file names of the package entry ids (the PS4 SDK's table; numbered ranges are generated).
const NAMED_ENTRIES: &[(u32, &str)] = &[
    (0x400, "license.dat"),
    (0x401, "license.info"),
    (0x402, "nptitle.dat"),
    (0x403, "npbind.dat"),
    (0x404, "selfinfo.dat"),
    (0x406, "imageinfo.dat"),
    (0x407, "target-deltainfo.dat"),
    (0x408, "origin-deltainfo.dat"),
    (0x409, "psreserved.dat"),
    (0x1000, "param.sfo"),
    (0x1001, "playgo-chunk.dat"),
    (0x1002, "playgo-chunk.sha"),
    (0x1003, "playgo-manifest.xml"),
    (0x1004, "pronunciation.xml"),
    (0x1005, "pronunciation.sig"),
    (0x1006, "pic1.png"),
    (0x1007, "pubtoolinfo.dat"),
    (0x1008, "app/playgo-chunk.dat"),
    (0x1009, "app/playgo-chunk.sha"),
    (0x100a, "app/playgo-manifest.xml"),
    (0x100b, "shareparam.json"),
    (0x100c, "shareoverlayimage.png"),
    (0x100d, "save_data.png"),
    (0x100e, "shareprivacyguardimage.png"),
    (0x1200, "icon0.png"),
    (0x1220, "pic0.png"),
    (0x1240, "snd0.at9"),
    (0x1260, "changeinfo/changeinfo.xml"),
    (0x1280, "icon0.dds"),
    (0x12a0, "pic0.dds"),
    (0x12c0, "pic1.dds"),
];

/// The sce_sys path of a package entry id, or `None` for an id with no known name.
pub fn entry_name(id: u32) -> Option<String> {
    if let Some((_, named)) = NAMED_ENTRIES.iter().find(|(entry, _)| *entry == id) {
        return Some((*named).to_string());
    }
    let in_range = |start: u32, count: u32| -> Option<u32> {
        (id >= start && id < start + count).then(|| id - start)
    };
    if let Some(n) = in_range(0x1201, 31) {
        return Some(format!("icon0_{n:02}.png"));
    }
    if let Some(n) = in_range(0x1241, 31) {
        return Some(format!("pic1_{n:02}.png"));
    }
    if let Some(n) = in_range(0x1261, 31) {
        return Some(format!("changeinfo/changeinfo_{n:02}.xml"));
    }
    if let Some(n) = in_range(0x1281, 31) {
        return Some(format!("icon0_{n:02}.dds"));
    }
    if let Some(n) = in_range(0x12c1, 31) {
        return Some(format!("pic1_{n:02}.dds"));
    }
    if let Some(n) = in_range(0x1400, 100) {
        return Some(format!("trophy/trophy{n:02}.trp"));
    }
    if let Some(n) = in_range(0x1600, 10) {
        return Some(format!("keymap_rp/{:03}.png", n + 1));
    }
    if (0x1610..0x1800).contains(&id) {
        let folder = (id - 0x1610) >> 4;
        let file = (id - 0x1610) & 0xf;
        if folder <= 30 && file < 10 {
            return Some(format!("keymap_rp/{folder:02}/{:03}.png", file + 1));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgEntry {
    pub id: u32,
    pub filename_offset: u32,
    pub flags1: u32,
    pub flags2: u32,
    pub offset: u32,
    pub size: u32,
    /// The entry's 32 bytes as stored (part of its decryption key).
    pub record: [u8; ENTRY_SIZE],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PkgHeader {
    pub content_id: String,
    /// CUSA00473: the content id's title part.
    pub title_id: String,
    pub drm_type: u32,
    pub content_type: u32,
    pub content_flags: u32,
    pub entry_count: u32,
    pub table_offset: u32,
    pub pfs_image_offset: u64,
    pub pfs_image_size: u64,
    pub pkg_size: u64,
}

/// A package that cannot be unpacked, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PkgError(pub String);

/// The unpack was stopped through its `signal` (the original's error named `AbortError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("stopped")]
pub struct AbortError;

fn pkg_error(key: &str) -> anyhow::Error {
    PkgError(t_main(key, None)).into()
}

/// The bytes at `at`; an error (Node's RangeError) when the buffer ends before them.
fn bytes_at<const N: usize>(b: &[u8], at: usize) -> anyhow::Result<[u8; N]> {
    at.checked_add(N)
        .and_then(|end| b.get(at..end))
        .and_then(|slice| <[u8; N]>::try_from(slice).ok())
        .ok_or_else(|| anyhow::anyhow!("The value of \"offset\" is out of range."))
}

fn u16_le(b: &[u8], at: usize) -> anyhow::Result<u16> {
    Ok(u16::from_le_bytes(bytes_at(b, at)?))
}

fn u32_le(b: &[u8], at: usize) -> anyhow::Result<u32> {
    Ok(u32::from_le_bytes(bytes_at(b, at)?))
}

fn u64_le(b: &[u8], at: usize) -> anyhow::Result<u64> {
    Ok(u64::from_le_bytes(bytes_at(b, at)?))
}

fn i64_le(b: &[u8], at: usize) -> anyhow::Result<i64> {
    Ok(i64::from_le_bytes(bytes_at(b, at)?))
}

fn u32_be(b: &[u8], at: usize) -> anyhow::Result<u32> {
    Ok(u32::from_be_bytes(bytes_at(b, at)?))
}

fn u64_be(b: &[u8], at: usize) -> anyhow::Result<u64> {
    Ok(u64::from_be_bytes(bytes_at(b, at)?))
}

pub fn parse_pkg_header(b: &[u8]) -> anyhow::Result<PkgHeader> {
    if b.len() < 0x440 || u32_be(b, 0)? != PKG_MAGIC {
        return Err(pkg_error("mainConvert.pkg.notPs4"));
    }
    // `toString('latin1').replace(/\0.*$/s, '')`: the text up to its first NUL.
    let content_id: String = b[0x40..0x64]
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as char)
        .collect();
    let title_id: String = content_id.chars().skip(7).take(9).collect();
    Ok(PkgHeader {
        content_id,
        title_id,
        drm_type: u32_be(b, 0x70)?,
        content_type: u32_be(b, 0x74)?,
        content_flags: u32_be(b, 0x78)?,
        entry_count: u32_be(b, 0x10)?,
        table_offset: u32_be(b, 0x18)?,
        pfs_image_offset: u64_be(b, 0x410)?,
        pfs_image_size: u64_be(b, 0x418)?,
        pkg_size: u64_be(b, 0x430)?,
    })
}

pub fn parse_entries(table: &[u8], count: usize) -> Vec<PkgEntry> {
    let mut entries = Vec::new();
    for i in 0..count {
        let at = i * ENTRY_SIZE;
        let Some(record) = table
            .get(at..at + ENTRY_SIZE)
            .and_then(|slice| <[u8; ENTRY_SIZE]>::try_from(slice).ok())
        else {
            break;
        };
        let word = |offset: usize| {
            u32::from_be_bytes([
                record[offset],
                record[offset + 1],
                record[offset + 2],
                record[offset + 3],
            ])
        };
        entries.push(PkgEntry {
            id: word(0),
            filename_offset: word(4),
            flags1: word(8),
            flags2: word(12),
            offset: word(16),
            size: word(20),
            record,
        });
    }
    entries
}

fn big_from_hex(hex: &str) -> Option<BigUint> {
    BigUint::parse_bytes(hex.as_bytes(), 16)
}

/// RSA-2048 decryption with PKCS#1 v1.5 padding, by hand (as the original did: Node refuses PKCS#1 v1.5 private
/// decryption). `None` when the padding is wrong: the data was not locked with this key (a retail package).
pub fn rsa_decrypt(key: &RsaKey, cipher: &[u8]) -> Option<Vec<u8>> {
    let n = big_from_hex(key.modulus)?;
    let d = big_from_hex(key.private_exponent)?;
    let m = BigUint::from_bytes_be(cipher).modpow(&d, &n);
    let bytes = m.to_bytes_be();
    if bytes.len() > 256 {
        return None;
    }
    let mut plain = vec![0u8; 256 - bytes.len()];
    plain.extend_from_slice(&bytes);
    if plain[0] != 0 || plain[1] != 2 {
        return None;
    }
    let end = plain[2..].iter().position(|b| *b == 0)? + 2;
    if end < 10 {
        return None;
    }
    Some(plain[end + 1..].to_vec())
}

/// AES-128-CBC without padding: `iv_key` is the IV (first half) and the key (second half). Data that does not fill
/// whole blocks is zero-filled for the cipher and cut back to its length.
fn aes_cbc_decrypt(iv_key: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let mut padded = data.to_vec();
    if padded.len() % 16 != 0 {
        padded.resize(padded.len() + 16 - padded.len() % 16, 0);
    }
    let cipher = Aes128::new(GenericArray::from_slice(&iv_key[16..32]));
    let mut previous = [0u8; 16];
    previous.copy_from_slice(&iv_key[..16]);
    for block in padded.chunks_exact_mut(16) {
        let mut stored = [0u8; 16];
        stored.copy_from_slice(block);
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
        for (b, p) in block.iter_mut().zip(previous.iter()) {
            *b ^= p;
        }
        previous = stored;
    }
    padded.truncate(data.len());
    padded
}

/// SHA-256 of the entry's record and DK3: the IV (first half) and key (second half) of an encrypted entry.
fn entry_iv_key(entry: &PkgEntry, dk3: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(entry.record);
    hash.update(dk3);
    hash.finalize().into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PfsKeys {
    pub data_key: [u8; 16],
    pub tweak_key: [u8; 16],
}

/// The PFS image's XTS keys, from the EKPFS and the image's seed.
pub fn pfs_keys(ekpfs: &[u8], seed: &[u8]) -> PfsKeys {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(ekpfs).expect("HMAC takes a key of any length");
    mac.update(&1u32.to_le_bytes());
    mac.update(seed);
    let d = mac.finalize().into_bytes();
    let mut tweak_key = [0u8; 16];
    let mut data_key = [0u8; 16];
    tweak_key.copy_from_slice(&d[..16]);
    data_key.copy_from_slice(&d[16..32]);
    PfsKeys {
        data_key,
        tweak_key,
    }
}

/// Which way [`xts_sectors`] goes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum XtsDirection {
    #[serde(rename = "decrypt")]
    Decrypt,
    #[serde(rename = "encrypt")]
    Encrypt,
}

impl XtsDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            XtsDirection::Decrypt => "decrypt",
            XtsDirection::Encrypt => "encrypt",
        }
    }
}

impl fmt::Display for XtsDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for XtsDirection {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "decrypt" => Ok(XtsDirection::Decrypt),
            "encrypt" => Ok(XtsDirection::Encrypt),
            other => Err(anyhow::anyhow!("unknown XtsDirection: {other}")),
        }
    }
}

/// AES-XTS over whole 0x1000-byte sectors, in place (IEEE 1619), built from the AES block cipher. Per sector, the
/// tweak is the sector number (little-endian) encrypted with the tweak key, then multiplied by x in GF(2^128) for
/// each 16-byte block; every block is XORed with its tweak before and after the data key's AES. The outer image's
/// first 16 sectors are left as they are.
pub fn xts_sectors(keys: &PfsKeys, data: &mut [u8], first_sector: u64, direction: XtsDirection) {
    let tweak_cipher = Aes128::new(GenericArray::from_slice(&keys.tweak_key));
    let data_cipher = Aes128::new(GenericArray::from_slice(&keys.data_key));
    for (index, sector_data) in data.chunks_exact_mut(SECTOR).enumerate() {
        let sector = first_sector.wrapping_add(index as u64);
        if sector < CLEAR_SECTORS {
            continue;
        }
        let mut t = [0u8; 16];
        t[..8].copy_from_slice(&sector.to_le_bytes());
        tweak_cipher.encrypt_block(GenericArray::from_mut_slice(&mut t));
        for block in sector_data.chunks_exact_mut(16) {
            for (b, tweak) in block.iter_mut().zip(t.iter()) {
                *b ^= tweak;
            }
            match direction {
                XtsDirection::Decrypt => {
                    data_cipher.decrypt_block(GenericArray::from_mut_slice(block))
                }
                XtsDirection::Encrypt => {
                    data_cipher.encrypt_block(GenericArray::from_mut_slice(block))
                }
            }
            for (b, tweak) in block.iter_mut().zip(t.iter()) {
                *b ^= tweak;
            }
            // t = t·x in GF(2^128), little-endian, with the polynomial x^128 + x^7 + x^2 + x + 1 (0x87).
            let carry = t[15] >> 7;
            for i in (1..16).rev() {
                t[i] = (t[i] << 1) | (t[i - 1] >> 7);
            }
            t[0] = (t[0] << 1) ^ if carry != 0 { 0x87 } else { 0 };
        }
    }
}

/// Decrypt whole sectors in place; `first_sector` is the sector number of `data`'s start in the image.
pub fn decrypt_sectors(keys: &PfsKeys, data: &mut [u8], first_sector: u64) {
    xts_sectors(keys, data, first_sector, XtsDirection::Decrypt);
}

/// The package file, with its size.
struct PkgFile {
    fh: File,
    size: u64,
}

impl PkgFile {
    async fn open(path: &Path) -> anyhow::Result<PkgFile> {
        let fh = File::open(path).await?;
        let size = fh.metadata().await?.len();
        Ok(PkgFile { fh, size })
    }

    /// `length` bytes from `offset`.
    ///
    /// PORT-NOTE: a read that would pass the end of the file is refused before any memory is set aside for it (the
    /// original filled a buffer of the whole length first and failed when the file ended): a damaged header cannot
    /// ask for more memory than the PC has.
    async fn read_at(&mut self, offset: u64, length: u64) -> anyhow::Result<Vec<u8>> {
        let within = offset
            .checked_add(length)
            .is_some_and(|end| end <= self.size);
        let length = usize::try_from(length).ok().filter(|_| within);
        let Some(length) = length else {
            return Err(pkg_error("mainConvert.pkg.endsEarly"));
        };
        let mut buf = vec![0u8; length];
        self.fh.seek(SeekFrom::Start(offset)).await?;
        match self.fh.read_exact(&mut buf).await {
            Ok(_) => Ok(buf),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(pkg_error("mainConvert.pkg.endsEarly"))
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// Reads the outer PFS image decrypted, through a window of whole sectors (reads are mostly in order).
struct OuterImage {
    window: Vec<u8>,
    window_start: u64,
    image_offset: u64,
    image_size: u64,
    keys: Option<PfsKeys>,
    window_size: u64,
}

impl OuterImage {
    fn new(image_offset: u64, image_size: u64, keys: Option<PfsKeys>) -> OuterImage {
        OuterImage {
            window: Vec::new(),
            window_start: 0,
            image_offset,
            image_size,
            keys,
            window_size: 8 * 1024 * 1024,
        }
    }

    async fn read(
        &mut self,
        file: &mut PkgFile,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Vec<u8>> {
        let outside = || pkg_error("mainConvert.pkg.fsOutsideImage");
        let last = offset.checked_add(length).ok_or_else(outside)?;
        if last > self.image_size {
            return Err(outside());
        }
        let in_window =
            offset >= self.window_start && last <= self.window_start + self.window.len() as u64;
        if !in_window {
            let sector = SECTOR as u64;
            let start = offset / sector * sector;
            let end = self.image_size.min(
                start
                    .saturating_add(self.window_size)
                    .max(last.div_ceil(sector).saturating_mul(sector)),
            );
            let read_from = self.image_offset.checked_add(start).ok_or_else(outside)?;
            let mut data = file.read_at(read_from, end - start).await?;
            if let Some(keys) = &self.keys {
                decrypt_sectors(keys, &mut data, start / sector);
            }
            self.window = data;
            self.window_start = start;
        }
        let at = (offset - self.window_start) as usize;
        Ok(self.window[at..at + length as usize].to_vec())
    }
}

#[derive(Debug, Clone, Copy)]
struct Inode {
    #[allow(dead_code)]
    mode: u16,
    size: i64,
    blocks: u32,
    /// The first data block (files and directories are stored in contiguous blocks).
    first: u64,
}

#[derive(Debug, Clone, Copy)]
struct FsLayout {
    block_size: u64,
    inode_size: u64,
    /// Offset of the block number in a block pointer (signed images put a 32-byte signature first).
    pointer_at: usize,
    is64: bool,
    inode_count: u64,
    superroot: u64,
}

fn read_layout(header: &[u8]) -> anyhow::Result<FsLayout> {
    if u64_le(header, 8)? != PFS_MAGIC {
        return Err(pkg_error("mainConvert.pkg.fsUnreadable"));
    }
    let mode = u16_le(header, 0x1c)?;
    let signed = (mode & 1) != 0;
    let is64 = (mode & 2) != 0;
    let pointer: u64 = (if signed { 32 } else { 0 }) + (if is64 { 8 } else { 4 });
    Ok(FsLayout {
        block_size: u64::from(u32_le(header, 0x20)?),
        inode_size: 0x64 + 17 * pointer,
        pointer_at: if signed { 32 } else { 0 },
        is64,
        inode_count: u64_le(header, 0x30)?,
        superroot: u64_le(header, 0x48)?,
    })
}

fn parse_inode(b: &[u8], layout: &FsLayout) -> anyhow::Result<Inode> {
    let at = 0x64 + layout.pointer_at;
    Ok(Inode {
        mode: u16_le(b, 0)?,
        size: i64_le(b, 8)?,
        blocks: u32_le(b, 0x60)?,
        first: if layout.is64 {
            u64_le(b, at)?
        } else {
            u64::from(u32_le(b, at)?)
        },
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirent {
    pub ino: u32,
    pub r#type: u32,
    pub name: String,
}

/// The entries of one directory block (it ends at an empty entry or the block's end).
pub fn parse_dirents(block: &[u8]) -> Vec<Dirent> {
    let mut out = Vec::new();
    let mut at: usize = 0;
    let word = |at: usize| -> u32 {
        u32::from_le_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]])
    };
    while at.saturating_add(16) <= block.len() {
        let ino = word(at);
        let r#type = word(at + 4);
        let name_length = word(at + 8) as usize;
        let ent_size = word(at + 12) as usize;
        // A blank entry ends the list (inode 0 alone is not one: ".." of a top folder names the superroot, inode 0).
        if r#type == 0
            || ent_size < 16
            || (at + 16)
                .checked_add(name_length)
                .is_none_or(|end| end > block.len())
        {
            break;
        }
        out.push(Dirent {
            ino,
            r#type,
            name: String::from_utf8_lossy(&block[at + 16..at + 16 + name_length]).into_owned(),
        });
        at = at.saturating_add(ent_size);
    }
    out
}

/// The PFSC image inside the outer file system: where it starts, and its table of block offsets.
struct Pfsc {
    start: u64,
    offsets: Vec<u64>,
    block_size: u64,
    block_count: u64,
}

/// The package file and its outer image: what every block is read through.
struct Io {
    file: PkgFile,
    outer: OuterImage,
}

impl Io {
    async fn outer_read(&mut self, offset: u64, length: u64) -> anyhow::Result<Vec<u8>> {
        self.outer.read(&mut self.file, offset, length).await
    }

    /// One block of the inner file system, out of the PFSC image.
    async fn inner_block(&mut self, pfsc: &Pfsc, i: u64) -> anyhow::Result<Vec<u8>> {
        if i >= pfsc.block_count {
            return Err(pkg_error("mainConvert.pkg.fsOutsideData"));
        }
        let from = pfsc.offsets[i as usize];
        let to = pfsc.offsets[i as usize + 1];
        if to < from || to - from > pfsc.block_size {
            return Err(pkg_error("mainConvert.pkg.imageDamaged"));
        }
        let at = pfsc
            .start
            .checked_add(from)
            .ok_or_else(|| pkg_error("mainConvert.pkg.fsOutsideImage"))?;
        let raw = self.outer_read(at, to - from).await?;
        pfsc_block(&raw, pfsc.block_size as usize)
    }
}

/// Where a file system's blocks come from.
enum BlockSource {
    /// The outer image itself.
    Outer,
    /// The PFSC image inside it.
    Inner(Pfsc),
}

/// A PFS read through a block reader: inodes, directories, file contents.
struct PfsReader {
    layout: FsLayout,
    source: BlockSource,
    inode_cache: HashMap<u64, Inode>,
}

impl PfsReader {
    fn new(layout: FsLayout, source: BlockSource) -> PfsReader {
        PfsReader {
            layout,
            source,
            inode_cache: HashMap::new(),
        }
    }

    async fn block(&self, io: &mut Io, index: u64) -> anyhow::Result<Vec<u8>> {
        match &self.source {
            BlockSource::Outer => {
                let at = index
                    .checked_mul(self.layout.block_size)
                    .ok_or_else(|| pkg_error("mainConvert.pkg.fsOutsideImage"))?;
                io.outer_read(at, self.layout.block_size).await
            }
            BlockSource::Inner(pfsc) => io.inner_block(pfsc, index).await,
        }
    }

    async fn inode(&mut self, io: &mut Io, ino: u64) -> anyhow::Result<Inode> {
        if let Some(cached) = self.inode_cache.get(&ino) {
            return Ok(*cached);
        }
        if ino >= self.layout.inode_count {
            return Err(pkg_error("mainConvert.pkg.fsMissingFile"));
        }
        let per_block = self.layout.block_size / self.layout.inode_size;
        // PORT-NOTE: a block too small for one inode divided by zero in the original (and failed further on); it is
        // an unreadable file system here.
        if per_block == 0 {
            return Err(pkg_error("mainConvert.pkg.fsUnreadable"));
        }
        let block = self.block(io, 1 + ino / per_block).await?;
        let at = ((ino % per_block) * self.layout.inode_size) as usize;
        let end = (at + self.layout.inode_size as usize).min(block.len());
        let inode = parse_inode(&block[at.min(end)..end], &self.layout)?;
        self.inode_cache.insert(ino, inode);
        Ok(inode)
    }

    async fn list(&mut self, io: &mut Io, ino: u64) -> anyhow::Result<Vec<Dirent>> {
        let dir = self.inode(io, ino).await?;
        let mut out: Vec<Dirent> = Vec::new();
        for i in 0..u64::from(dir.blocks) {
            let index = dir
                .first
                .checked_add(i)
                .ok_or_else(|| pkg_error("mainConvert.pkg.fsOutsideImage"))?;
            out.extend(parse_dirents(&self.block(io, index).await?));
        }
        out.retain(|e| e.r#type == DIRENT_FILE || e.r#type == DIRENT_DIR);
        Ok(out)
    }

    async fn find(&mut self, io: &mut Io, ino: u64, name: &str) -> anyhow::Result<Option<Dirent>> {
        Ok(self
            .list(io, ino)
            .await?
            .into_iter()
            .find(|e| e.name == name))
    }
}

/// `inflateSync(raw, { maxOutputLength: limit })` (zlib), or `inflateRawSync` without the zlib header: `None` when
/// the data is not a whole stream or inflates past `limit`.
fn inflate(raw: &[u8], zlib_header: bool, limit: usize) -> Option<Vec<u8>> {
    let mut decoder = Decompress::new(zlib_header);
    let mut out: Vec<u8> = Vec::with_capacity(limit + 1);
    loop {
        let consumed = decoder.total_in() as usize;
        let produced = decoder.total_out();
        let status = decoder
            .decompress_vec(
                raw.get(consumed..).unwrap_or(&[]),
                &mut out,
                FlushDecompress::Finish,
            )
            .ok()?;
        if out.len() > limit {
            return None;
        }
        if status == Status::StreamEnd {
            return Some(out);
        }
        // Nothing more came out and nothing more went in: the stream is cut short.
        if decoder.total_in() as usize == consumed && decoder.total_out() == produced {
            return None;
        }
    }
}

/// One block of the PFSC image: stored, compressed (zlib) or empty, always `block_size` long.
pub fn pfsc_block(raw: &[u8], block_size: usize) -> anyhow::Result<Vec<u8>> {
    if raw.len() == block_size {
        return Ok(raw.to_vec());
    }
    if raw.is_empty() {
        return Ok(vec![0u8; block_size]);
    }
    if raw.len() > block_size {
        return Err(pkg_error("mainConvert.pkg.blockTooLarge"));
    }
    let mut out = match inflate(raw, true, block_size).or_else(|| inflate(raw, false, block_size)) {
        Some(out) => out,
        None => return Err(pkg_error("mainConvert.pkg.blockDecompress")),
    };
    if out.len() > block_size {
        return Err(pkg_error("mainConvert.pkg.blockDecompressLarge"));
    }
    out.resize(block_size, 0);
    Ok(out)
}

/// A path inside the game folder that cannot climb out of it.
fn safe_join(root: &Path, parts: &[&str]) -> anyhow::Result<PathBuf> {
    for p in parts {
        if p.is_empty()
            || *p == "."
            || *p == ".."
            || p.chars().any(|c| {
                matches!(
                    c,
                    '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
                )
            })
        {
            return Err(PkgError(t_main(
                "mainConvert.pkg.badName",
                Some(&translate_vars! { "name" => *p }),
            ))
            .into());
        }
    }
    let mut joined = root.to_path_buf();
    for p in parts {
        joined.push(p);
    }
    let path = lexical_normalize(&joined);
    let prefix = format!(
        "{}{}",
        lexical_normalize(root).to_string_lossy(),
        std::path::MAIN_SEPARATOR
    );
    if !path.to_string_lossy().starts_with(&prefix) {
        return Err(pkg_error("mainConvert.pkg.unsafePath"));
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpackProgress {
    /// Bytes of game files written so far, of `total`.
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnpackResult {
    pub header: PkgHeader,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Default)]
pub struct UnpackOptions {
    pub signal: Option<CancellationToken>,
    pub on_progress: Option<Arc<dyn Fn(UnpackProgress) + Send + Sync>>,
}

struct FileJob {
    path: PathBuf,
    inode: Inode,
    /// The file's size, never below zero.
    size: u64,
}

fn aborted(signal: Option<&CancellationToken>) -> anyhow::Result<()> {
    if signal.is_some_and(|s| s.is_cancelled()) {
        return Err(AbortError.into());
    }
    Ok(())
}

struct PackageKeys {
    dk3: Vec<u8>,
    ekpfs: Vec<u8>,
}

/// The package's keys: DK3 (for encrypted sce_sys entries) and the EKPFS (for its file system).
async fn package_keys(file: &mut PkgFile, entries: &[PkgEntry]) -> anyhow::Result<PackageKeys> {
    let keys_entry = entries.iter().find(|e| e.id == ENTRY_KEYS);
    let image_entry = entries.iter().find(|e| e.id == IMAGE_KEY);
    let (Some(keys_entry), Some(image_entry)) = (keys_entry, image_entry) else {
        return Err(pkg_error("mainConvert.pkg.noKeys"));
    };
    let keys = file
        .read_at(u64::from(keys_entry.offset), 32 + 7 * 32 + 7 * 256)
        .await?;
    let dk3 = rsa_decrypt(
        &PKG_DERIVED_KEY3,
        &keys[32 + 7 * 32 + 3 * 256..32 + 7 * 32 + 4 * 256],
    );
    let locked = file.read_at(u64::from(image_entry.offset), 256).await?;
    let image_key = dk3.as_ref().map(|dk3| {
        aes_cbc_decrypt(
            &entry_iv_key(image_entry, &dk3[..dk3.len().min(32)]),
            &locked,
        )
    });
    let ekpfs = image_key.and_then(|image_key| rsa_decrypt(&FAKE_KEY, &image_key));
    match (dk3, ekpfs) {
        (Some(dk3), Some(ekpfs)) if ekpfs.len() >= 32 => Ok(PackageKeys {
            dk3: dk3[..dk3.len().min(32)].to_vec(),
            ekpfs: ekpfs[..32].to_vec(),
        }),
        _ => Err(pkg_error("mainConvert.pkg.retail")),
    }
}

/// The package's sce_sys files (param.sfo, icon0.png, trophies…), decrypted where they are locked with DK3.
async fn write_sce_sys(
    file: &mut PkgFile,
    entries: &[PkgEntry],
    dk3: &[u8],
    out_dir: &Path,
) -> anyhow::Result<u64> {
    let names_entry = entries.iter().find(|e| e.id == ENTRY_NAMES);
    let names = match names_entry {
        Some(entry) => Some(
            file.read_at(u64::from(entry.offset), u64::from(entry.size))
                .await?,
        ),
        None => None,
    };
    let mut written: u64 = 0;
    for entry in entries {
        if entry.id < FIRST_SCE_SYS {
            continue;
        }
        let mut name = entry_name(entry.id).filter(|n| !n.is_empty());
        if name.is_none() {
            if let Some(names) = &names {
                let from = entry.filename_offset as usize;
                if from != 0 && from < names.len() {
                    let end = names[from..]
                        .iter()
                        .position(|b| *b == 0)
                        .map_or(names.len(), |at| from + at);
                    name = Some(String::from_utf8_lossy(&names[from..end]).into_owned());
                }
            }
        }
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            continue;
        };
        let data = if entry.flags1 & 0x8000_0000 != 0 {
            // Locked entries: only key 3 (DK3) is known; the others (Sony's) stay out. The cipher text fills whole
            // 16-byte blocks (entries are aligned to 16 in the package), past the entry's size.
            if (entry.flags2 & 0xf000) >> 12 != 3 {
                continue;
            }
            let whole = file
                .read_at(
                    u64::from(entry.offset),
                    u64::from(entry.size).div_ceil(16) * 16,
                )
                .await?;
            let mut data = aes_cbc_decrypt(&entry_iv_key(entry, dk3), &whole);
            data.truncate(entry.size as usize);
            data
        } else {
            file.read_at(u64::from(entry.offset), u64::from(entry.size))
                .await?
        };
        let parts: Vec<&str> = name.split('/').collect();
        let path = safe_join(&out_dir.join("sce_sys"), &parts)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&path, &data).await?;
        written += 1;
    }
    Ok(written)
}

/// The hidden folder a package is unpacked into before it takes its name (the ROM scan skips dot names).
pub fn unpacking_folder(out_dir: impl AsRef<Path>) -> PathBuf {
    let out_dir = out_dir.as_ref();
    let name = out_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    out_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join(format!(".{name}.unpacking"))
}

const RM_FORCE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// Unpack the fake PS4 package at `pkg_path` into the game folder `out_dir`, which must not exist. Everything is
/// written into a hidden folder beside it (left over by an earlier unpack that PlayOut quit during: emptied first),
/// renamed to `out_dir` only once complete, so a half-written folder is never taken for a game or for a finished
/// unpack. Fails with a [`PkgError`] holding the reason a package cannot be unpacked, or an [`AbortError`] when
/// `signal` stops it; either way nothing of it stays.
pub async fn unpack_ps4_pkg(
    pkg_path: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
    options: UnpackOptions,
) -> anyhow::Result<UnpackResult> {
    let pkg_path = pkg_path.as_ref().to_path_buf();
    let out_dir = out_dir.as_ref().to_path_buf();
    let work = unpacking_folder(&out_dir);
    rm(&work, RM_FORCE).await?;
    let unpacked: anyhow::Result<UnpackResult> = async {
        let result = unpack_into(&pkg_path, &work, &options).await?;
        // Rust's rename replaces an empty folder on Windows, which Node's refused: a folder there is an error first.
        let renamed = if cfg!(windows) && tokio::fs::metadata(&out_dir).await.is_ok() {
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        } else {
            tokio::fs::rename(&work, &out_dir).await
        };
        if let Err(err) = renamed {
            // Windows refuses to rename onto a folder (EPERM), elsewhere EEXIST/ENOTEMPTY: say why.
            if tokio::fs::metadata(&out_dir).await.is_ok() {
                let folder = out_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Err(PkgError(t_main(
                    "mainConvert.pkg.folderAppeared",
                    Some(&translate_vars! { "folder" => folder }),
                ))
                .into());
            }
            return Err(err.into());
        }
        Ok(result)
    }
    .await;
    if unpacked.is_err() {
        let _ = rm(&work, RM_FORCE).await;
    }
    unpacked
}

async fn unpack_into(
    pkg_path: &Path,
    out_dir: &Path,
    options: &UnpackOptions,
) -> anyhow::Result<UnpackResult> {
    let signal = options.signal.as_ref();
    let on_progress = options.on_progress.as_ref();
    let mut file = PkgFile::open(pkg_path).await?;
    let file_size = file.size;
    let header = parse_pkg_header(&file.read_at(0, file_size.min(0x1000)).await?)?;
    if header.pkg_size > file_size {
        return Err(pkg_error("mainConvert.pkg.incomplete"));
    }
    if header.pfs_image_size == 0
        || header
            .pfs_image_offset
            .checked_add(header.pfs_image_size)
            .is_none_or(|end| end > file_size)
    {
        return Err(pkg_error("mainConvert.pkg.noImage"));
    }
    let entries = parse_entries(
        &file
            .read_at(
                u64::from(header.table_offset),
                u64::from(header.entry_count) * ENTRY_SIZE as u64,
            )
            .await?,
        header.entry_count as usize,
    );
    let PackageKeys { dk3, ekpfs } = package_keys(&mut file, &entries).await?;

    // The outer PFS: its header is in the clear; the rest is encrypted when its mode says so.
    let outer_header = file.read_at(header.pfs_image_offset, 0x400).await?;
    let outer_layout = read_layout(&outer_header)?;
    let encrypted = (u16_le(&outer_header, 0x1c)? & 4) != 0;
    let keys = encrypted.then(|| pfs_keys(&ekpfs, &outer_header[0x370..0x380]));
    let mut io = Io {
        file,
        outer: OuterImage::new(header.pfs_image_offset, header.pfs_image_size, keys),
    };
    let mut outer_fs = PfsReader::new(outer_layout, BlockSource::Outer);
    let outer_root = outer_fs
        .find(&mut io, outer_layout.superroot, "uroot")
        .await?;
    let image = match outer_root {
        Some(root) => {
            outer_fs
                .find(&mut io, u64::from(root.ino), "pfs_image.dat")
                .await?
        }
        None => None,
    };
    let Some(image) = image else {
        return Err(pkg_error("mainConvert.pkg.noImageFile"));
    };
    let image_inode = outer_fs.inode(&mut io, u64::from(image.ino)).await?;
    let outside = || pkg_error("mainConvert.pkg.fsOutsideImage");
    let pfsc_start = image_inode
        .first
        .checked_mul(outer_layout.block_size)
        .ok_or_else(outside)?;
    let pfsc_header = io.outer_read(pfsc_start, 0x30).await?;
    if u32_le(&pfsc_header, 0)? != PFSC_MAGIC {
        return Err(pkg_error("mainConvert.pkg.imageDamaged"));
    }
    let block_size = u64_le(&pfsc_header, 0x10)?;
    let offsets_at = u64_le(&pfsc_header, 0x18)?;
    let data_length = u64_le(&pfsc_header, 0x28)?;
    if block_size == 0 || block_size > 0x10_0000 {
        return Err(pkg_error("mainConvert.pkg.imageDamaged"));
    }
    let block_count = data_length.div_ceil(block_size);
    let table_at = pfsc_start.checked_add(offsets_at).ok_or_else(outside)?;
    let table_length = block_count
        .checked_add(1)
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(outside)?;
    let table = io.outer_read(table_at, table_length).await?;
    let mut offsets: Vec<u64> = Vec::with_capacity(block_count as usize + 1);
    for i in 0..=block_count as usize {
        offsets.push(u64_le(&table, i * 8)?);
    }
    drop(table);
    let pfsc = Pfsc {
        start: pfsc_start,
        offsets,
        block_size,
        block_count,
    };

    let inner_layout = read_layout(&io.inner_block(&pfsc, 0).await?)?;
    if inner_layout.block_size != block_size {
        return Err(pkg_error("mainConvert.pkg.blockSizes"));
    }
    let mut inner = PfsReader::new(inner_layout, BlockSource::Inner(pfsc));
    let Some(root) = inner.find(&mut io, inner_layout.superroot, "uroot").await? else {
        return Err(pkg_error("mainConvert.pkg.noUroot"));
    };

    // Every folder and file first (for the total), then the contents in block order.
    let mut files: Vec<FileJob> = Vec::new();
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root.ino]);
    // The walk, depth first: each level's entries still to look at, and the folder they are in.
    let mut levels: Vec<(std::vec::IntoIter<Dirent>, PathBuf)> = vec![(
        inner.list(&mut io, u64::from(root.ino)).await?.into_iter(),
        out_dir.to_path_buf(),
    )];
    loop {
        let (entry, path) = match levels.last_mut() {
            None => break,
            Some((entries, path)) => match entries.next() {
                Some(entry) => (entry, path.clone()),
                None => {
                    levels.pop();
                    continue;
                }
            },
        };
        aborted(signal)?;
        if !seen.insert(entry.ino) {
            continue;
        }
        let target = safe_join(&path, &[entry.name.as_str()])?;
        if entry.r#type == DIRENT_DIR {
            folders.push(target.clone());
            let entries = inner.list(&mut io, u64::from(entry.ino)).await?;
            levels.push((entries.into_iter(), target));
        } else {
            let inode = inner.inode(&mut io, u64::from(entry.ino)).await?;
            // PORT-NOTE: a size below zero (a damaged inode) counted against the total in the original; it is an
            // empty file here.
            files.push(FileJob {
                path: target,
                inode,
                size: u64::try_from(inode.size).unwrap_or(0),
            });
        }
    }
    files.sort_by_key(|f| f.inode.first);
    let total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));

    tokio::fs::create_dir(out_dir).await?;
    let sce_sys = write_sce_sys(&mut io.file, &entries, &dk3, out_dir).await?;
    for folder in &folders {
        tokio::fs::create_dir_all(folder).await?;
    }
    let BlockSource::Inner(pfsc) = &inner.source else {
        return Err(pkg_error("mainConvert.pkg.imageDamaged"));
    };
    let mut done: u64 = 0;
    let mut last_report: Option<Instant> = None;
    for file in &files {
        let mut out = File::create(&file.path).await?;
        let mut left = file.size;
        let mut i: u64 = 0;
        while left > 0 {
            aborted(signal)?;
            if i >= u64::from(file.inode.blocks) {
                return Err(pkg_error("mainConvert.pkg.fileShort"));
            }
            let index = file.inode.first.checked_add(i).ok_or_else(outside)?;
            let block = io.inner_block(pfsc, index).await?;
            let take = left.min(block_size);
            out.write_all(&block[..take as usize]).await?;
            // The write is over before anything else happens: a stop right after leaves no file open.
            out.flush().await?;
            left -= take;
            done += take;
            if let Some(on_progress) = on_progress {
                if last_report.is_none_or(|at| at.elapsed() > Duration::from_millis(250)) {
                    last_report = Some(Instant::now());
                    on_progress(UnpackProgress { done, total });
                }
            }
            i += 1;
        }
        out.flush().await?;
    }
    if let Some(on_progress) = on_progress {
        on_progress(UnpackProgress { done: total, total });
    }
    Ok(UnpackResult {
        header,
        files: files.len() as u64 + sce_sys,
        bytes: total,
    })
}

/// The package's header and title, read without unpacking (`None` when it is not a PS4 package).
pub async fn read_pkg_header(pkg_path: impl AsRef<Path>) -> anyhow::Result<Option<PkgHeader>> {
    let mut file = PkgFile::open(pkg_path.as_ref()).await?;
    let header = match file.read_at(0, 0x1000).await {
        Ok(bytes) => parse_pkg_header(&bytes).ok(),
        Err(_) => None,
    };
    Ok(header)
}
