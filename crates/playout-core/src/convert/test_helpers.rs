//! A small fake PS4 package built the way the real ones are (tests): an entry table with keys locked by the public fake
//! keys, an encrypted outer PFS holding pfs_image.dat, and inside it a PFSC image of an inner PFS with the game files.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use num_bigint::BigUint;
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::ps4_keys::{RsaKey, FAKE_KEY, PKG_DERIVED_KEY3};
use super::ps4_pkg::{pfs_keys, xts_sectors, PfsKeys, XtsDirection, PKG_MAGIC};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakePkgFile {
    /// Path inside the game folder, `/`-separated.
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakePkgOptions {
    pub files: Vec<FakePkgFile>,
    pub content_id: Option<String>,
    /// The image key locked with a key PlayOut does not have (a retail package).
    pub retail: Option<bool>,
    /// sce_sys entries: id → contents; locked with DK3 when `locked` lists the id. (In id order, as a JavaScript
    /// object with number keys is.)
    pub entries: Option<BTreeMap<u32, Vec<u8>>>,
    pub locked: Option<Vec<u32>>,
}

const B: usize = 0x10000;

fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn put_u16_le(b: &mut [u8], at: usize, value: u16) {
    b[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32_le(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64_le(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_u32_be(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn put_u64_be(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_be_bytes());
}

/// `source.copy(target, at)`.
fn copy_into(target: &mut [u8], at: usize, source: &[u8]) {
    target[at..at + source.len()].copy_from_slice(source);
}

fn ceil_to(value: usize, step: usize) -> usize {
    value.div_ceil(step) * step
}

/// RSA-2048 encryption with PKCS#1 v1.5 padding, with the key's public exponent (65537).
fn rsa_encrypt(key: &RsaKey, message: &[u8]) -> Vec<u8> {
    let mut pad = random_bytes(256 - 3 - message.len());
    for b in pad.iter_mut() {
        *b = 1 + (*b % 255);
    }
    let mut block = vec![0u8, 2];
    block.extend_from_slice(&pad);
    block.push(0);
    block.extend_from_slice(message);
    let n = BigUint::parse_bytes(key.modulus.as_bytes(), 16).expect("the key's modulus is hex");
    let c = BigUint::from_bytes_be(&block).modpow(&BigUint::from(65537u32), &n);
    let bytes = c.to_bytes_be();
    let mut out = vec![0u8; 256 - bytes.len()];
    out.extend_from_slice(&bytes);
    out
}

fn aes_cbc_encrypt(iv_key: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let mut padded = data.to_vec();
    if padded.len() % 16 != 0 {
        padded.resize(padded.len() + 16 - padded.len() % 16, 0);
    }
    let cipher = Aes128::new(GenericArray::from_slice(&iv_key[16..32]));
    let mut previous = [0u8; 16];
    previous.copy_from_slice(&iv_key[..16]);
    for block in padded.chunks_exact_mut(16) {
        for (b, p) in block.iter_mut().zip(previous.iter()) {
            *b ^= p;
        }
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
        previous.copy_from_slice(block);
    }
    padded
}

struct Node {
    ino: u32,
    name: String,
    dir: bool,
    data: Option<Vec<u8>>,
    children: Vec<Node>,
}

struct DirentSpec {
    ino: u32,
    r#type: u32,
    name: String,
}

fn dirent(ino: u32, r#type: u32, name: &str) -> DirentSpec {
    DirentSpec {
        ino,
        r#type,
        name: name.to_string(),
    }
}

fn dirents(entries: &[DirentSpec]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        let name = e.name.as_bytes();
        let size = ceil_to(16 + name.len(), 8);
        let mut b = vec![0u8; size];
        put_u32_le(&mut b, 0, e.ino);
        put_u32_le(&mut b, 4, e.r#type);
        put_u32_le(&mut b, 8, name.len() as u32);
        put_u32_le(&mut b, 12, size as u32);
        copy_into(&mut b, 16, name);
        out.extend_from_slice(&b);
    }
    out
}

#[derive(Clone, Default)]
struct FsInode {
    dir: bool,
    data: Vec<u8>,
}

struct FsSpec {
    signed: bool,
    /// ino → inode fields; blocks are filled in as data is laid out.
    inodes: Vec<FsInode>,
    superroot: u64,
}

/// A PFS image of `B`-sized blocks: header, the inode table, then every inode's data in order.
fn build_pfs(spec: &FsSpec, seed: Option<&[u8]>) -> Vec<u8> {
    let pointer: usize = if spec.signed { 36 } else { 4 };
    let inode_size = 0x64 + 17 * pointer;
    let per_block = B / inode_size;
    let table_blocks = spec.inodes.len().div_ceil(per_block);
    let mut next = 1 + table_blocks;
    let placed: Vec<(usize, usize)> = spec
        .inodes
        .iter()
        .map(|n| {
            let blocks = n.data.len().div_ceil(B);
            let first = next;
            next += blocks;
            (first, blocks)
        })
        .collect();
    let mut image = vec![0u8; next * B];
    put_u64_le(&mut image, 0, 1);
    put_u64_le(&mut image, 8, 20_130_315);
    put_u16_le(
        &mut image,
        0x1c,
        if spec.signed { 0x1 | 0x4 | 0x8 } else { 0x8 },
    );
    put_u32_le(&mut image, 0x20, B as u32);
    put_u64_le(&mut image, 0x28, next as u64);
    put_u64_le(&mut image, 0x30, spec.inodes.len() as u64);
    put_u64_le(&mut image, 0x48, spec.superroot);
    if let Some(seed) = seed {
        copy_into(&mut image, 0x370, seed);
    }
    for (ino, n) in spec.inodes.iter().enumerate() {
        let (first, blocks) = placed[ino];
        let at = (1 + ino / per_block) * B + (ino % per_block) * inode_size;
        put_u16_le(
            &mut image,
            at,
            if n.dir {
                0x4000 | 0x16d
            } else {
                0x8000 | 0x124
            },
        );
        put_u64_le(&mut image, at + 8, n.data.len() as u64);
        put_u32_le(&mut image, at + 0x60, blocks as u32);
        for i in 0..blocks.min(12) {
            put_u32_le(
                &mut image,
                at + 0x64 + i * pointer + if spec.signed { 32 } else { 0 },
                (first + i) as u32,
            );
        }
        copy_into(&mut image, first * B, &n.data);
    }
    image
}

fn dir_data(own: u32, parent: u32, children: &[Node]) -> Vec<u8> {
    let mut entries = vec![dirent(own, 4, "."), dirent(parent, 5, "..")];
    entries.extend(
        children
            .iter()
            .map(|c| dirent(c.ino, if c.dir { 3 } else { 2 }, &c.name)),
    );
    dirents(&entries)
}

fn fill(inodes: &mut [FsInode], nodes: &[Node], parent: u32) {
    for n in nodes {
        if n.dir {
            inodes[n.ino as usize] = FsInode {
                dir: true,
                data: dir_data(n.ino, parent, &n.children),
            };
            fill(inodes, &n.children, n.ino);
        } else {
            inodes[n.ino as usize] = FsInode {
                dir: false,
                data: n.data.clone().unwrap_or_default(),
            };
        }
    }
}

/// Lay a tree out as a PFS spec: superroot (0) → flat_path_table (1), uroot (2) → the tree.
fn fs_spec(root: &[Node], signed: bool, count: usize) -> FsSpec {
    let mut inodes: Vec<FsInode> = vec![FsInode::default(); count];
    inodes[0] = FsInode {
        dir: true,
        data: dirents(&[dirent(1, 2, "flat_path_table"), dirent(2, 3, "uroot")]),
    };
    inodes[1] = FsInode {
        dir: false,
        data: vec![0u8; 16],
    };
    inodes[2] = FsInode {
        dir: true,
        data: dir_data(2, 0, root),
    };
    fill(&mut inodes, root, 2);
    FsSpec {
        signed,
        inodes,
        superroot: 0,
    }
}

fn insert(level: &mut Vec<Node>, parts: &[&str], data: &[u8], ino: &mut u32) {
    let Some((part, rest)) = parts.split_first() else {
        return;
    };
    let last = rest.is_empty();
    let at = match level.iter().position(|n| n.name == *part) {
        Some(at) => at,
        None => {
            level.push(Node {
                ino: *ino,
                name: (*part).to_string(),
                dir: !last,
                data: last.then(|| data.to_vec()),
                children: Vec::new(),
            });
            *ino += 1;
            level.len() - 1
        }
    };
    insert(&mut level[at].children, rest, data, ino);
}

fn tree(files: &[FakePkgFile]) -> (Vec<Node>, usize) {
    let mut ino: u32 = 3;
    let mut root: Vec<Node> = Vec::new();
    for f in files {
        let parts: Vec<&str> = f.path.split('/').collect();
        insert(&mut root, &parts, &f.data, &mut ino);
    }
    (root, ino as usize)
}

/// `deflateSync(raw)`.
fn deflate(raw: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(raw)
        .expect("writing into memory does not fail");
    encoder.finish().expect("writing into memory does not fail")
}

/// The inner image as PFSC: header, the block offset table, then each block deflated (or stored when that is not
/// smaller).
fn pfsc(inner: &[u8]) -> Vec<u8> {
    let n = inner.len() / B;
    let mut blocks: Vec<Vec<u8>> = Vec::with_capacity(n);
    for i in 0..n {
        let raw = &inner[i * B..(i + 1) * B];
        let packed = deflate(raw);
        blocks.push(if packed.len() < B {
            packed
        } else {
            raw.to_vec()
        });
    }
    let table_at = 0x30;
    let data_at = ceil_to(table_at + (n + 1) * 8, 16);
    let mut header = vec![0u8; data_at];
    put_u32_le(&mut header, 0, 0x4353_4650);
    put_u32_le(&mut header, 0x0c, B as u32);
    put_u64_le(&mut header, 0x10, B as u64);
    put_u64_le(&mut header, 0x18, table_at as u64);
    put_u64_le(&mut header, 0x20, data_at as u64);
    put_u64_le(&mut header, 0x28, inner.len() as u64);
    let mut at = data_at;
    for i in 0..=n {
        put_u64_le(&mut header, table_at + i * 8, at as u64);
        if i < n {
            at += blocks[i].len();
        }
    }
    let mut out = header;
    for block in &blocks {
        out.extend_from_slice(block);
    }
    out
}

/// The outer image encrypted as packages are (AES-XTS from the 17th sector; checked against a second implementation
/// in ps4_pkg_tests).
fn encrypt_outer(image: &mut [u8], keys: &PfsKeys) {
    xts_sectors(keys, image, 0, XtsDirection::Encrypt);
}

/// The whole package file.
pub fn build_fake_pkg(options: FakePkgOptions) -> Vec<u8> {
    let content_id = options
        .content_id
        .clone()
        .unwrap_or_else(|| "UP0000-CUSA99999_00-PLAYOUTTEST00001".to_string());
    let (root, count) = tree(&options.files);
    let inner = build_pfs(&fs_spec(&root, false, count), None);
    let image = pfsc(&inner);
    let seed = random_bytes(16);
    let mut outer = build_pfs(
        &FsSpec {
            signed: true,
            superroot: 0,
            inodes: vec![
                FsInode {
                    dir: true,
                    data: dirents(&[dirent(1, 2, "flat_path_table"), dirent(2, 3, "uroot")]),
                },
                FsInode {
                    dir: false,
                    data: vec![0u8; 16],
                },
                FsInode {
                    dir: true,
                    data: dirents(&[
                        dirent(2, 4, "."),
                        dirent(0, 5, ".."),
                        dirent(3, 2, "pfs_image.dat"),
                    ]),
                },
                FsInode {
                    dir: false,
                    data: image,
                },
            ],
        },
        Some(&seed),
    );
    let ekpfs = random_bytes(32);
    let keys = pfs_keys(&ekpfs, &seed);
    encrypt_outer(&mut outer, &keys);

    // The entry table: keys, image key, then the sce_sys files.
    let dk3 = random_bytes(32);
    let sce_sys: Vec<(u32, Vec<u8>)> = options
        .entries
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let is_locked = |id: u32| options.locked.as_ref().is_some_and(|l| l.contains(&id));
    let mut ids: Vec<u32> = vec![0x10, 0x20];
    ids.extend(sce_sys.iter().map(|(id, _)| *id));
    let table_at: usize = 0x2000;
    let body_at = table_at + 0x1000;
    let mut sizes: HashMap<u32, usize> =
        HashMap::from([(0x10, 32 + 7 * 32 + 7 * 256), (0x20, 256)]);
    for (id, data) in &sce_sys {
        sizes.insert(*id, ceil_to(data.len(), 16));
    }
    let mut offsets: HashMap<u32, usize> = HashMap::new();
    let mut at = body_at;
    for id in &ids {
        offsets.insert(*id, at);
        at += ceil_to(sizes[id], 16);
    }
    let pfs_at = ceil_to(at, B);
    let mut records: HashMap<u32, [u8; 32]> = HashMap::new();
    for id in &ids {
        let mut r = [0u8; 32];
        put_u32_be(&mut r, 0, *id);
        let locked_entry = is_locked(*id);
        put_u32_be(&mut r, 8, if locked_entry { 0x8000_0000 } else { 0 });
        put_u32_be(&mut r, 12, if locked_entry { 0x3000 } else { 0 });
        put_u32_be(&mut r, 16, offsets[id] as u32);
        let own = sce_sys.iter().find(|(entry, _)| entry == id);
        put_u32_be(
            &mut r,
            20,
            own.map_or(sizes[id], |(_, data)| data.len()) as u32,
        );
        records.insert(*id, r);
    }
    let iv_key = |id: u32| -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(records[&id]);
        hash.update(&dk3);
        hash.finalize().into()
    };

    let mut pkg = vec![0u8; pfs_at + outer.len()];
    let pkg_length = pkg.len() as u64;
    put_u32_be(&mut pkg, 0, PKG_MAGIC);
    put_u32_be(&mut pkg, 0x10, ids.len() as u32);
    put_u32_be(&mut pkg, 0x18, table_at as u32);
    // `pkg.write(contentId, 0x40, 'latin1')`
    let latin1: Vec<u8> = content_id.chars().map(|c| c as u32 as u8).collect();
    copy_into(&mut pkg, 0x40, &latin1);
    put_u32_be(&mut pkg, 0x70, 0xf);
    put_u32_be(&mut pkg, 0x74, 0x1a);
    put_u64_be(&mut pkg, 0x410, pfs_at as u64);
    put_u64_be(&mut pkg, 0x418, outer.len() as u64);
    put_u64_be(&mut pkg, 0x430, pkg_length);
    for (i, id) in ids.iter().enumerate() {
        copy_into(&mut pkg, table_at + i * 32, &records[id]);
    }

    let mut key_block = vec![0u8; sizes[&0x10]];
    copy_into(
        &mut key_block,
        32 + 7 * 32 + 3 * 256,
        &rsa_encrypt(&PKG_DERIVED_KEY3, &dk3),
    );
    copy_into(&mut pkg, offsets[&0x10], &key_block);
    let locked_ekpfs = if options.retail == Some(true) {
        random_bytes(256)
    } else {
        rsa_encrypt(&FAKE_KEY, &ekpfs)
    };
    copy_into(
        &mut pkg,
        offsets[&0x20],
        &aes_cbc_encrypt(&iv_key(0x20), &locked_ekpfs),
    );
    for (id, data) in &sce_sys {
        let stored = if is_locked(*id) {
            aes_cbc_encrypt(&iv_key(*id), data)
        } else {
            data.clone()
        };
        copy_into(&mut pkg, offsets[id], &stored);
    }
    copy_into(&mut pkg, pfs_at, &outer);
    pkg
}
