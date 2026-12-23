//! Synthetic Xbox 360 data for the achievement readers' tests (no game files): an XDBF block, an LZX stream, an XEX2
//! executable around a tiny image, and an XDVDFS disc image. Only the tests use it.

use std::collections::{BTreeMap, HashMap};

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use indexmap::IndexMap;

use super::xex::{XEX_HEADER, XEX_RETAIL_KEY};

fn be32(n: u32) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}

fn be16(n: u16) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}

fn put_be32(buf: &mut [u8], at: usize, n: u32) {
    buf[at..at + 4].copy_from_slice(&n.to_be_bytes());
}

fn put_le32(buf: &mut [u8], at: usize, n: u32) {
    buf[at..at + 4].copy_from_slice(&n.to_le_bytes());
}

fn put_le16(buf: &mut [u8], at: usize, n: u16) {
    buf[at..at + 2].copy_from_slice(&n.to_le_bytes());
}

/// `buf.write(text, at, 'latin1')`: one byte per character.
fn put_latin1(buf: &mut [u8], at: usize, text: &str) {
    for (i, c) in text.chars().enumerate() {
        buf[at + i] = c as u32 as u8;
    }
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FakeAchievement {
    pub id: u16,
    pub name: String,
    pub description: String,
    pub unachieved: Option<String>,
    pub gamerscore: u16,
    pub flags: Option<u32>,
}

/// What [`build_xdbf`] may be told.
#[derive(Debug, Clone, Default)]
pub struct BuildXdbfOptions {
    pub default_language: Option<u32>,
    /// Other languages' string tables, by language id: how a text reads in each.
    pub other: BTreeMap<u32, fn(&str) -> String>,
    /// Leave out the English table.
    pub no_english: bool,
}

struct Section {
    ns: u16,
    id: u64,
    data: Vec<u8>,
}

/// An XDBF block with an XACH table and string tables (English unless left out, plus `other` languages by id).
pub fn build_xdbf(achievements: &[FakeAchievement], options: Option<BuildXdbfOptions>) -> Vec<u8> {
    let options = options.unwrap_or_default();
    let mut texts: Vec<String> = Vec::new();
    let mut id_of = |s: &str| -> u16 {
        if let Some(i) = texts.iter().position(|t| t == s) {
            return (i + 1) as u16;
        }
        texts.push(s.to_string());
        texts.len() as u16
    };
    let entries: Vec<Vec<u8>> = achievements
        .iter()
        .map(|a| {
            concat(&[
                &be16(a.id),
                &be16(id_of(&a.name)),
                &be16(id_of(&a.description)),
                &be16(id_of(a.unachieved.as_deref().unwrap_or(""))),
                &be32(0x1000 + a.id as u32),
                &be16(a.gamerscore),
                &be16(0),
                &be32(a.flags.unwrap_or(0x8)),
                &[0u8; 16],
            ])
        })
        .collect();
    let section = |tag: &str, body: &[u8]| -> Vec<u8> {
        concat(&[tag.as_bytes(), &be32(1), &be32(body.len() as u32), body])
    };
    let xach = section(
        "XACH",
        &concat(&[&be16(achievements.len() as u16), &entries.concat()]),
    );
    let xstr = |map: &dyn Fn(&str) -> String| -> Vec<u8> {
        let mut body = be16(texts.len() as u16);
        for (i, t) in texts.iter().enumerate() {
            let s = map(t).into_bytes();
            body.extend(be16((i + 1) as u16));
            body.extend(be16(s.len() as u16));
            body.extend(s);
        }
        section("XSTR", &body)
    };
    let mut sections: Vec<Section> = vec![
        Section {
            ns: 1,
            id: 0x58414348,
            data: xach,
        },
        Section {
            ns: 1,
            id: 0x58535443,
            data: section("XSTC", &be32(options.default_language.unwrap_or(1))),
        },
    ];
    // (A JS object's integer keys come in ascending order: the BTreeMap's.)
    for (lang, map) in &options.other {
        sections.push(Section {
            ns: 3,
            id: *lang as u64,
            data: xstr(map),
        });
    }
    if !options.no_english && !options.other.contains_key(&1) {
        sections.push(Section {
            ns: 3,
            id: 1,
            data: xstr(&|s: &str| s.to_string()),
        });
    }
    let table_length = sections.len() + 2;
    let free_length = 1usize;
    let mut offset = 0u32;
    let mut table = vec![0u8; table_length * 18];
    for (i, s) in sections.iter().enumerate() {
        table[i * 18..i * 18 + 2].copy_from_slice(&s.ns.to_be_bytes());
        table[i * 18 + 2..i * 18 + 10].copy_from_slice(&s.id.to_be_bytes());
        put_be32(&mut table, i * 18 + 10, offset);
        put_be32(&mut table, i * 18 + 14, s.data.len() as u32);
        offset += s.data.len() as u32;
    }
    let mut out = concat(&[
        b"XDBF",
        &be32(0x10000),
        &be32(table_length as u32),
        &be32(sections.len() as u32),
        &be32(free_length as u32),
        &be32(1),
        &table,
        &vec![0u8; free_length * 8],
    ]);
    for s in &sections {
        out.extend_from_slice(&s.data);
    }
    out
}

/// Bits written most significant first into 16-bit little-endian words, as an LZX decoder reads them.
#[derive(Debug, Clone, Default)]
pub struct LzxBits {
    words: Vec<u16>,
    cur: u32,
    n: u32,
    raw: Vec<Vec<u8>>,
}

impl LzxBits {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bits(&mut self, value: u32, count: u32) -> &mut Self {
        for i in (0..count).rev() {
            let bit = if i < 32 { (value >> i) & 1 } else { 0 };
            self.cur = (self.cur << 1) | bit;
            self.n += 1;
            if self.n == 16 {
                self.words.push(self.cur as u16);
                self.cur = 0;
                self.n = 0;
            }
        }
        self
    }

    /// Pad to the next word.
    pub fn flush(&mut self) -> &mut Self {
        if self.n != 0 {
            self.bits(0, 16 - self.n);
        }
        self
    }

    /// Before an uncompressed block's bytes: the decoder skips to the next word, a whole one when already aligned.
    pub fn align_for_raw(&mut self) -> &mut Self {
        if self.n == 0 {
            self.bits(0, 16);
        } else {
            self.flush();
        }
        let taken = self.take();
        self.raw.push(taken);
        self
    }

    /// Raw bytes (an uncompressed block).
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.raw.push(b.to_vec());
        self
    }

    fn take(&mut self) -> Vec<u8> {
        let out: Vec<u8> = self.words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.words.clear();
        out
    }

    pub fn done(&mut self) -> Vec<u8> {
        self.flush();
        let taken = self.take();
        self.raw.push(taken);
        self.raw.concat()
    }
}

/// One symbol's canonical Huffman code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalCode {
    pub code: u32,
    pub len: u32,
}

/// Canonical Huffman codes for code lengths (as LZX assigns them).
pub fn canonical_codes(lens: &[u32]) -> HashMap<usize, CanonicalCode> {
    let mut out = HashMap::new();
    let mut code = 0u32;
    for bits in 1..=16u32 {
        for (s, &len) in lens.iter().enumerate() {
            if len != bits {
                continue;
            }
            out.insert(s, CanonicalCode { code, len: bits });
            code += 1;
        }
        code <<= 1;
    }
    out
}

/// Write one pretree and the deltas from `prev` to `next` over [first, last) (then copy next into prev).
///
/// Panics when the deltas need more pretree symbols than this test writer can code (the TypeScript threw).
pub fn write_lens(w: &mut LzxBits, prev: &mut [u32], next: &[u32], first: usize, last: usize) {
    let at = |lens: &[u32], x: usize| -> i64 { lens.get(x).copied().unwrap_or(0) as i64 };
    let syms: Vec<usize> = (first..last)
        .map(|x| ((at(prev, x) - at(next, x) + 17) % 17) as usize)
        .collect();
    let mut used: Vec<usize> = syms.clone();
    used.sort_unstable();
    used.dedup();
    if used.len() == 1 {
        used.push(if used[0] == 18 { 17 } else { 18 });
    }
    let shape: &[u32] = match used.len() {
        2 => &[1, 1],
        3 => &[1, 2, 2],
        4 => &[2, 2, 2, 2],
        _ => panic!("too many pretree symbols for the test writer"),
    };
    let mut pre = [0u32; 20];
    for (i, &s) in used.iter().enumerate() {
        pre[s] = shape[i];
    }
    for &l in &pre {
        w.bits(l, 4);
    }
    let codes = canonical_codes(&pre);
    for s in &syms {
        let c = codes[s];
        w.bits(c.code, c.len);
    }
    for x in first..last {
        if x < prev.len() {
            prev[x] = next.get(x).copied().unwrap_or(0);
        }
    }
}

/// An LZX stream (no x86 translation) holding `data` in one uncompressed block.
pub fn lzx_stored(data: &[u8]) -> Vec<u8> {
    let mut w = LzxBits::new();
    w.bits(0, 1);
    w.bits(3, 3)
        .bits((data.len() >> 8) as u32, 16)
        .bits((data.len() & 0xff) as u32, 8);
    w.align_for_raw();
    let mut r = [0u8; 12];
    put_le32(&mut r, 0, 1);
    put_le32(&mut r, 4, 1);
    put_le32(&mut r, 8, 1);
    w.bytes(&r).bytes(data);
    if data.len() & 1 != 0 {
        w.bytes(&[0u8]);
    }
    w.done()
}

/// AES-128-CBC encryption with a zero IV (whole blocks).
fn encrypt(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut previous = [0u8; 16];
    let mut out = Vec::with_capacity(data.len());
    for block in data.chunks_exact(16) {
        let mut b = [0u8; 16];
        for (i, slot) in b.iter_mut().enumerate() {
            *slot = block[i] ^ previous[i];
        }
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut b));
        previous = b;
        out.extend_from_slice(&b);
    }
    out
}

fn pad16(b: &[u8]) -> Vec<u8> {
    let mut out = b.to_vec();
    if out.len() % 16 != 0 {
        out.resize(out.len() + 16 - out.len() % 16, 0);
    }
    out
}

pub const IMAGE_BASE: u32 = 0x82000000;

/// A small PE-like image ("MZ") with `xdbf` at offset 0x400.
pub fn fake_image(xdbf: &[u8]) -> Vec<u8> {
    let mut image = vec![0u8; 0x400 + xdbf.len() + 0x100];
    put_latin1(&mut image, 0, "MZ");
    put_latin1(&mut image, 0x10, "not a real program");
    image[0x400..0x400 + xdbf.len()].copy_from_slice(xdbf);
    image
}

/// What [`build_xex`] builds.
#[derive(Debug, Clone, Default)]
pub struct BuildXexOptions {
    pub image: Vec<u8>,
    pub title_id: String,
    /// 0 none, 1 basic, 2 LZX.
    pub compression: u8,
    /// Default: true.
    pub encrypt: Option<bool>,
    pub devkit: bool,
    pub resource_size: Option<u32>,
}

/// An XEX2 file around `image`: `compression` 0 none, 1 basic (the zero run after the header written as a zero
/// run), 2 LZX (two blocks, the stream split in chunks); encrypted with the retail key (or the devkit key) unless
/// `encrypt` is false. Its resource `title_id` points at offset 0x400 of the image.
pub fn build_xex(options: BuildXexOptions) -> Vec<u8> {
    let image = &options.image;
    let title_id = &options.title_id;
    let compression = options.compression;
    let encrypted = options.encrypt.unwrap_or(true);
    const DATA: usize = 0x1000;
    const FORMAT: usize = 0x100;
    const EXEC: usize = 0x180;
    const RES: usize = 0x200;
    const SEC: usize = 0x300;
    let flag = be16(if encrypted { 1 } else { 0 });
    let format: Vec<u8>;
    let data: Vec<u8>;
    if compression == 0 {
        format = concat(&[&be32(8), &flag, &be16(0)]);
        data = image.clone();
    } else if compression == 1 {
        // [0, 0x40) data, [0x40, 0x400) zeros, the rest data.
        let blocks: [(u32, u32); 2] = [(0x40, 0x400 - 0x40), (image.len() as u32 - 0x400, 0)];
        let mut f = concat(&[&be32(8 + blocks.len() as u32 * 8), &flag, &be16(1)]);
        for (data_size, zero_size) in blocks {
            f.extend(be32(data_size));
            f.extend(be32(zero_size));
        }
        format = f;
        data = concat(&[&image[..0x40], &image[0x400..]]);
    } else {
        let stream = lzx_stored(image);
        let half = stream.len() / 2;
        let chunk = |b: &[u8]| -> Vec<u8> { concat(&[&be16(b.len() as u16), b]) };
        // Block 2 first (block 1 names its size), each: next size, 20-byte hash, chunks, a zero length.
        let block2 = concat(&[&be32(0), &[0u8; 20], &chunk(&stream[half..]), &be16(0)]);
        let block1 = concat(&[
            &be32(block2.len() as u32),
            &[0u8; 20],
            &chunk(&stream[..10]),
            &chunk(&stream[10..half]),
            &be16(0),
        ]);
        format = concat(&[
            &be32(36),
            &flag,
            &be16(2),
            &be32(0x8000),
            &be32(block1.len() as u32),
            &[0u8; 20],
        ]);
        data = concat(&[&block1, &block2]);
    }
    let session: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
        0xFF,
    ];
    let key: [u8; 16] = if options.devkit {
        [0u8; 16]
    } else {
        XEX_RETAIL_KEY
    };
    let file_key = encrypt(&key, &session);
    let payload = if encrypted {
        encrypt(&session, &pad16(&data))
    } else {
        data
    };

    let headers: [(u32, u32); 4] = [
        (XEX_HEADER.file_format, FORMAT as u32),
        (XEX_HEADER.execution_info, EXEC as u32),
        (XEX_HEADER.resource_info, RES as u32),
        (XEX_HEADER.image_base, IMAGE_BASE),
    ];
    let mut head = vec![0u8; DATA];
    put_latin1(&mut head, 0, "XEX2");
    put_be32(&mut head, 0x08, DATA as u32);
    put_be32(&mut head, 0x10, SEC as u32);
    put_be32(&mut head, 0x14, headers.len() as u32);
    for (i, (k, v)) in headers.iter().enumerate() {
        put_be32(&mut head, 0x18 + i * 8, *k);
        put_be32(&mut head, 0x18 + i * 8 + 4, *v);
    }
    head[FORMAT..FORMAT + format.len()].copy_from_slice(&format);
    put_be32(
        &mut head,
        EXEC + 0x0c,
        u32::from_str_radix(title_id, 16).unwrap_or(0),
    );
    put_be32(&mut head, RES, 4 + 16);
    put_latin1(&mut head, RES + 4, title_id);
    put_be32(&mut head, RES + 12, IMAGE_BASE + 0x400);
    put_be32(
        &mut head,
        RES + 16,
        options
            .resource_size
            .unwrap_or(image.len() as u32 - 0x400 - 0x100),
    );
    put_be32(&mut head, SEC + 0x04, image.len() as u32);
    put_be32(&mut head, SEC + 0x110, IMAGE_BASE);
    head[SEC + 0x150..SEC + 0x160].copy_from_slice(&file_key);
    concat(&[&head, &payload])
}

/// An XISO (partition at 0) with files in its root folder.
pub fn build_xiso(files: &IndexMap<String, Vec<u8>>) -> Vec<u8> {
    const SECTOR: usize = 2048;
    let mut names: Vec<&String> = files.keys().collect();
    names.sort_by_key(|name| name.to_lowercase());
    let root_sector = 33usize;
    let mut dir = vec![0xffu8; SECTOR];
    let mut at = 0usize;
    let mut sector = 34usize;
    let mut sectors: Vec<usize> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let size = files[*name].len();
        sectors.push(sector);
        let entry_length = 14 + name.len();
        let next = if i + 1 < names.len() {
            (at + entry_length + 3) & !3
        } else {
            0
        };
        put_le16(&mut dir, at, 0);
        put_le16(&mut dir, at + 2, (next / 4) as u16);
        put_le32(&mut dir, at + 4, sector as u32);
        put_le32(&mut dir, at + 8, size as u32);
        dir[at + 12] = 0x20;
        dir[at + 13] = name.len() as u8;
        put_latin1(&mut dir, at + 14, name);
        sector += size.div_ceil(SECTOR).max(1);
        at = next;
    }
    let mut image = vec![0u8; sector * SECTOR];
    put_latin1(&mut image, 32 * SECTOR, "MICROSOFT*XBOX*MEDIA");
    put_le32(&mut image, 32 * SECTOR + 20, root_sector as u32);
    put_le32(&mut image, 32 * SECTOR + 24, SECTOR as u32);
    image[root_sector * SECTOR..root_sector * SECTOR + SECTOR].copy_from_slice(&dir);
    for (i, name) in names.iter().enumerate() {
        let data = &files[*name];
        image[sectors[i] * SECTOR..sectors[i] * SECTOR + data.len()].copy_from_slice(data);
    }
    image
}
