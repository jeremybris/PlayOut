//! Reading one file from the root folder of an Xbox / Xbox 360 disc image (the XDVDFS file system of an XISO or a
//! full retail image), written for PlayOut from the format's public description: enough to take default.xex out of
//! the player's own disc image without unpacking it.

use std::collections::HashSet;
use std::io::SeekFrom;
use std::path::Path;

use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const SECTOR: u64 = 2048;
const MAGIC: &[u8] = b"MICROSOFT*XBOX*MEDIA";
/// Where the game partition starts: a rebuilt XISO, then full XGD3, XGD2 and XGD1 images.
const PARTITIONS: [u64; 4] = [0, 0x2080000, 0xfd90000, 0x18300000];
/// Folders bigger than this are not read (a root folder is a few kilobytes).
const MAX_DIR: u32 = 4 * 1024 * 1024;
/// Files bigger than this are not read.
const MAX_FILE: u32 = 96 * 1024 * 1024;

/// Up to `length` bytes at `position` (fewer at the file's end).
async fn read_at(fh: &mut File, position: u64, length: usize) -> std::io::Result<Vec<u8>> {
    fh.seek(SeekFrom::Start(position)).await?;
    let mut buf = vec![0u8; length];
    let mut read = 0usize;
    while read < length {
        let n = fh.read(&mut buf[read..]).await?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);
    Ok(buf)
}

fn le16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn le32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// A file found in a folder table.
struct Found {
    sector: u32,
    size: u32,
}

/// Find `name` (any case) in a folder table: a binary tree of entries, walked whole.
fn find_in_dir(table: &[u8], name: &str) -> Option<Found> {
    let want = name.to_lowercase();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut stack: Vec<usize> = vec![0];
    while let Some(at) = stack.pop() {
        if seen.contains(&at) || at + 14 > table.len() {
            continue;
        }
        seen.insert(at);
        let left = le16(table, at);
        let right = le16(table, at + 2);
        if left == 0xffff && right == 0xffff {
            continue;
        }
        let sector = le32(table, at + 4);
        let size = le32(table, at + 8);
        let attrs = table[at + 12];
        let length = table[at + 13] as usize;
        if at + 14 + length > table.len() {
            continue;
        }
        // latin1: each byte is its own character.
        let entry: String = table[at + 14..at + 14 + length]
            .iter()
            .map(|&b| b as char)
            .collect();
        if entry.to_lowercase() == want && attrs & 0x10 == 0 {
            return Some(Found { sector, size });
        }
        if left != 0 && left != 0xffff {
            stack.push(left as usize * 4);
        }
        if right != 0 && right != 0xffff {
            stack.push(right as usize * 4);
        }
    }
    None
}

/// A file in the image's root folder (e.g. "default.xex"), or `None` when the image has none or is not XDVDFS.
/// Fails when the image cannot be opened or read.
pub async fn read_xdvdfs_root_file(
    image: impl AsRef<Path>,
    name: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut fh = File::open(image.as_ref()).await?;
    for base in PARTITIONS {
        let vd = read_at(&mut fh, base + 32 * SECTOR, 32).await?;
        if vd.len() < 28 || &vd[..20] != MAGIC {
            continue;
        }
        let root_sector = le32(&vd, 20);
        let root_size = le32(&vd, 24);
        if root_size == 0 || root_size > MAX_DIR {
            return Ok(None);
        }
        let table = read_at(
            &mut fh,
            base + root_sector as u64 * SECTOR,
            root_size as usize,
        )
        .await?;
        let Some(hit) = find_in_dir(&table, name) else {
            return Ok(None);
        };
        if hit.size > MAX_FILE {
            return Ok(None);
        }
        let data = read_at(
            &mut fh,
            base + hit.sector as u64 * SECTOR,
            hit.size as usize,
        )
        .await?;
        return Ok((data.len() == hit.size as usize).then_some(data));
    }
    Ok(None)
}
