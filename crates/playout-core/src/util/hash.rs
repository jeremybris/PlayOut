//! File and string hashes (port of `src/main/util/hash.ts`).

use std::path::Path;

use md5::Md5;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::AsyncReadExt;

/// The CRC-32 (IEEE, reflected) table; also ZipCrypto's (`util::zip`).
pub(crate) const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

pub fn crc32_update(crc: u32, chunk: &[u8]) -> u32 {
    let mut c = crc ^ 0xffff_ffff;
    for byte in chunk {
        c = CRC_TABLE[((c ^ u32::from(*byte)) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffff_ffff
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileHashes {
    pub size: u64,
    pub crc32: String,
    pub md5: String,
    pub sha1: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HashFileOptions {
    /// A larger file is not hashed (`None`). `None` or 0: no cap.
    pub max_bytes: Option<u64>,
}

/// Stream a file once and compute size, CRC32, MD5 and SHA-1 (all lower-case hex, CRC zero-padded to 8). `None` for
/// a file that cannot be read, or that is larger than `options.max_bytes`.
pub async fn hash_file(path: impl AsRef<Path>, options: HashFileOptions) -> Option<FileHashes> {
    let max_bytes = options.max_bytes.filter(|max| *max != 0);
    let mut file = tokio::fs::File::open(path.as_ref()).await.ok()?;
    let mut md5 = Md5::new();
    let mut sha1 = Sha1::new();
    let mut crc = 0u32;
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if max_bytes.is_some_and(|max| size > max) {
            return None;
        }
        let chunk = &buf[..n];
        md5.update(chunk);
        sha1.update(chunk);
        crc = crc32_update(crc, chunk);
    }
    Some(FileHashes {
        size,
        crc32: format!("{crc:08x}"),
        md5: hex::encode(md5.finalize()),
        sha1: hex::encode(sha1.finalize()),
    })
}

pub fn sha1_hex(input: &str) -> String {
    hex::encode(Sha1::digest(input.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_standard_check_value_and_can_be_fed_in_parts() {
        assert_eq!(crc32_update(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(
            crc32_update(crc32_update(0, b"1234"), b"56789"),
            0xcbf4_3926
        );
        assert_eq!(sha1_hex("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[tokio::test]
    async fn hashes_a_file_once_and_gives_up_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.bin");
        std::fs::write(&file, b"123456789").unwrap();
        let hashes = hash_file(&file, HashFileOptions::default()).await.unwrap();
        assert_eq!(
            hashes,
            FileHashes {
                size: 9,
                crc32: "cbf43926".into(),
                md5: "25f9e794323b453885f5181f1b624d0b".into(),
                sha1: "f7c3bc1d808e04732adf679965ccc34ca7ae3441".into(),
            }
        );
        let capped = HashFileOptions { max_bytes: Some(8) };
        assert_eq!(hash_file(&file, capped).await, None);
        assert_eq!(
            hash_file(dir.path().join("missing"), HashFileOptions::default()).await,
            None
        );
    }
}
