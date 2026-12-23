//! A reader for Xbox 360 executables (XEX2, the format of a game's default.xex), written for PlayOut from the
//! format's public description: the headers, the title id, and the image (decrypted with the publicly known retail
//! key, as the Xenia emulator publishes it, and unpacked from its basic or LZX compression), so the game's own
//! achievement table (its XDBF resource) can be read. Only AES-128-CBC is used.

use std::collections::HashMap;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;

use super::lzx::{lzx_steps, run_async, run_sync, step, Steps};

/// The publicly known XEX2 retail key (docs/LICENSES.md "Xbox 360 executable key").
pub const XEX_RETAIL_KEY: [u8; 16] = [
    0x20, 0xB1, 0x85, 0xA5, 0x9D, 0x28, 0xFD, 0xC3, 0x40, 0x58, 0x3F, 0xBB, 0x08, 0x96, 0xBF, 0x91,
];
/// Development kit executables use an all-zero key.
const XEX_DEVKIT_KEY: [u8; 16] = [0u8; 16];

const MAGIC_XEX2: u32 = 0x58455832;

/// The optional header keys read here (the TypeScript's `XEX_HEADER` object).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XexHeaderKeys {
    pub file_format: u32,
    pub resource_info: u32,
    pub execution_info: u32,
    pub image_base: u32,
}

pub const XEX_HEADER: XexHeaderKeys = XexHeaderKeys {
    file_format: 0x000003ff,
    resource_info: 0x000002ff,
    execution_info: 0x00040006,
    image_base: 0x00010201,
};
/// Images bigger than this are not unpacked (a game's executable is tens of megabytes at most).
const MAX_IMAGE: u32 = 128 * 1024 * 1024;
/// An LZX image may be at most this many times its compressed stream (plus a megabyte): executables shrink to a
/// third or so; a stream claiming far more is a decompression bomb.
const MAX_LZX_RATIO: u64 = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct XexError(pub String);

fn xex_error(message: &str) -> anyhow::Error {
    XexError(message.to_string()).into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XexResource {
    pub name: String,
    pub address: u32,
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XexHeaders {
    /// Offset of the image data in the file.
    pub data_offset: u32,
    pub security_offset: u32,
    /// Optional header key -> its inline value, or the offset of its data.
    pub headers: HashMap<u32, u32>,
    pub title_id: Option<String>,
    pub image_base: u32,
    pub image_size: u32,
    /// 0 none, 1 encrypted.
    pub encryption: u16,
    /// 0 none, 1 basic (zero runs), 2 LZX, 3 delta patch.
    pub compression: u16,
    pub resources: Vec<XexResource>,
}

/// A big-endian 32-bit value; an error when it is past the buffer's end (Node's RangeError).
fn be32(buf: &[u8], at: u64) -> anyhow::Result<u32> {
    let at = usize::try_from(at).ok();
    at.and_then(|at| buf.get(at..at.checked_add(4)?))
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| anyhow::anyhow!("The value of \"offset\" is out of range"))
}

/// A big-endian 16-bit value; an error when it is past the buffer's end.
fn be16(buf: &[u8], at: u64) -> anyhow::Result<u16> {
    let at = usize::try_from(at).ok();
    at.and_then(|at| buf.get(at..at.checked_add(2)?))
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| anyhow::anyhow!("The value of \"offset\" is out of range"))
}

/// The headers of an XEX2 file; fails with [`XexError`] when it is not one.
pub fn read_xex_headers(buf: &[u8]) -> anyhow::Result<XexHeaders> {
    let len = buf.len() as u64;
    if buf.len() < 0x18 || be32(buf, 0)? != MAGIC_XEX2 {
        return Err(xex_error("not an XEX2 file"));
    }
    let data_offset = be32(buf, 0x08)?;
    let security_offset = be32(buf, 0x10)?;
    let count = be32(buf, 0x14)? as u64;
    if count > 1024 || 0x18 + count * 8 > len {
        return Err(xex_error("bad header count"));
    }
    if security_offset as u64 + 0x180 > len || data_offset as u64 > len {
        return Err(xex_error("truncated header"));
    }
    let mut headers: HashMap<u32, u32> = HashMap::new();
    for i in 0..count {
        let at = 0x18 + i * 8;
        headers.insert(be32(buf, at)?, be32(buf, at + 4)?);
    }
    let data_at = |key: u32, size: u64| -> Option<u64> {
        headers
            .get(&key)
            .map(|&v| v as u64)
            .filter(|v| v + size <= len)
    };
    let exec = data_at(XEX_HEADER.execution_info, 0x18);
    let title_num = match exec {
        Some(exec) => be32(buf, exec + 0x0c)?,
        None => 0,
    };
    let image_base = match headers.get(&XEX_HEADER.image_base) {
        Some(&v) => v,
        None => be32(buf, security_offset as u64 + 0x110)?,
    };
    let image_size = be32(buf, security_offset as u64 + 0x04)?;
    let format = data_at(XEX_HEADER.file_format, 8);
    let mut resources: Vec<XexResource> = Vec::new();
    if let Some(res) = data_at(XEX_HEADER.resource_info, 4) {
        let size = be32(buf, res)? as u64;
        let mut at = res + 4;
        while at + 16 <= res + size && at + 16 <= len {
            let start = at as usize;
            // latin1, without the NULs that pad it.
            let name: String = buf[start..start + 8].iter().map(|&b| b as char).collect();
            resources.push(XexResource {
                name: name.trim_end_matches('\0').to_string(),
                address: be32(buf, at + 8)?,
                size: be32(buf, at + 12)?,
            });
            at += 16;
        }
    }
    let (encryption, compression) = match format {
        Some(format) => (be16(buf, format + 4)?, be16(buf, format + 6)?),
        None => (0, 0),
    };
    Ok(XexHeaders {
        data_offset,
        security_offset,
        title_id: (title_num != 0).then(|| format!("{title_num:08X}")),
        image_base,
        image_size,
        encryption,
        compression,
        resources,
        headers,
    })
}

/// Bytes decrypted per step.
const AES_STEP: usize = 4 * 1024 * 1024;

/// AES-128-CBC decryption with a zero IV, no padding: whole 16-byte blocks, fed in parts.
struct CbcDecryptor {
    cipher: Aes128,
    previous: [u8; 16],
}

impl CbcDecryptor {
    fn new(key: &[u8; 16]) -> Self {
        CbcDecryptor {
            cipher: Aes128::new(GenericArray::from_slice(key)),
            previous: [0u8; 16],
        }
    }

    /// Decrypt `data` (whole blocks) onto the end of `out`.
    fn update(&mut self, data: &[u8], out: &mut Vec<u8>) {
        for block in data.chunks_exact(16) {
            let mut plain = [0u8; 16];
            plain.copy_from_slice(block);
            self.cipher
                .decrypt_block(GenericArray::from_mut_slice(&mut plain));
            for (p, prev) in plain.iter_mut().zip(self.previous.iter()) {
                *p ^= prev;
            }
            self.previous.copy_from_slice(block);
            out.extend_from_slice(&plain);
        }
    }
}

/// AES-128-CBC with a zero IV, no padding (whole 16-byte blocks only; what is left over is kept as it is), a few
/// megabytes per step.
async fn aes_cbc_decrypt(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let whole = data.len() - (data.len() % 16);
    let mut decryptor = CbcDecryptor::new(key);
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0usize;
    while at < whole {
        let end = (at + AES_STEP).min(whole);
        decryptor.update(&data[at..end], &mut out);
        step().await;
        at += AES_STEP;
    }
    if whole != data.len() {
        out.extend_from_slice(&data[whole..]);
    }
    out
}

/// The image from the file's data (already decrypted).
async fn unpack(buf: &[u8], h: &XexHeaders, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    if h.image_size == 0 || h.image_size > MAX_IMAGE {
        return Err(xex_error("bad image size"));
    }
    let image_size = h.image_size as usize;
    if h.compression == 0 {
        let mut image = vec![0u8; image_size];
        let n = data.len().min(image_size);
        image[..n].copy_from_slice(&data[..n]);
        return Ok(image);
    }
    // A compression other than none was read from the file format header, so the header is there.
    let format = h
        .headers
        .get(&XEX_HEADER.file_format)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("no file format header"))? as u64;
    if h.compression == 1 {
        // Basic: runs of data, each followed by a run of zeros.
        let info_size = be32(buf, format)? as u64;
        let mut image = vec![0u8; image_size];
        let mut src = 0u64;
        let mut dst = 0u64;
        let mut at = format + 8;
        while at + 8 <= format + info_size {
            let data_size = be32(buf, at)? as u64;
            let zero_size = be32(buf, at + 4)? as u64;
            if src + data_size > data.len() as u64
                || dst + data_size + zero_size > image_size as u64
            {
                return Err(xex_error("bad basic block"));
            }
            let (s, d, n) = (src as usize, dst as usize, data_size as usize);
            image[d..d + n].copy_from_slice(&data[s..s + n]);
            src += data_size;
            dst += data_size + zero_size;
            at += 8;
        }
        return Ok(image);
    }
    if h.compression == 2 {
        // LZX: a chain of blocks (each names the next one's size), each a list of length-prefixed chunks of one
        // stream.
        let window_size = be32(buf, format + 8)?;
        if !window_size.is_power_of_two() {
            return Err(xex_error("bad LZX window"));
        }
        let window_bits = window_size.trailing_zeros();
        let mut block_size = be32(buf, format + 12)? as u64;
        let mut stream: Vec<u8> = Vec::new();
        let mut p = 0u64;
        while block_size != 0 {
            if p + block_size > data.len() as u64 || block_size < 24 {
                return Err(xex_error("bad LZX block"));
            }
            let next = p + block_size;
            let next_size = be32(data, p)? as u64;
            let mut q = p + 24;
            loop {
                if q + 2 > next {
                    return Err(xex_error("bad LZX chunk"));
                }
                let size = be16(data, q)? as u64;
                q += 2;
                if size == 0 {
                    break;
                }
                if q + size > next {
                    return Err(xex_error("bad LZX chunk"));
                }
                stream.extend_from_slice(&data[q as usize..(q + size) as usize]);
                q += size;
            }
            p = next;
            block_size = next_size;
        }
        // A stream that claims far more than real executables unpack to is refused before anything is decoded.
        if h.image_size as u64 > stream.len() as u64 * MAX_LZX_RATIO + 1024 * 1024 {
            return Err(xex_error("image too big for its compressed data"));
        }
        return Ok(lzx_steps(&stream, image_size, window_bits).await?);
    }
    Err(xex_error("delta-compressed executables are not supported"))
}

/// The decrypted, unpacked image (a PE file: it starts with "MZ"), in steps.
async fn image_work(buf: &[u8], h: &XexHeaders) -> anyhow::Result<Vec<u8>> {
    let raw = buf.get(h.data_offset as usize..).unwrap_or(&[]);
    if h.encryption == 0 {
        return unpack(buf, h, raw).await;
    }
    if h.encryption != 1 {
        return Err(xex_error("unknown encryption"));
    }
    let key_at = h.security_offset as usize + 0x150;
    let mut last: Option<anyhow::Error> = None;
    for key in [&XEX_RETAIL_KEY, &XEX_DEVKIT_KEY] {
        let attempt: anyhow::Result<Option<Vec<u8>>> = async {
            let file_key = buf
                .get(key_at..key_at + 16)
                .ok_or_else(|| anyhow::anyhow!("no file key"))?;
            // One block: decrypted at once.
            let mut session = Vec::with_capacity(16);
            CbcDecryptor::new(key).update(file_key, &mut session);
            let mut session_key = [0u8; 16];
            session_key.copy_from_slice(&session);
            let plain = aes_cbc_decrypt(&session_key, raw).await;
            let image = unpack(buf, h, &plain).await?;
            Ok((image.len() >= 2 && image[0] == 0x4d && image[1] == 0x5a).then_some(image))
        }
        .await;
        match attempt {
            Ok(Some(image)) => return Ok(image),
            Ok(None) => {}
            Err(err) => last = Some(err),
        }
    }
    Err(match last {
        Some(err) if err.is::<XexError>() => err,
        _ => xex_error("the image could not be decrypted"),
    })
}

/// The decrypted, unpacked image (a PE file: it starts with "MZ"). Fails with [`XexError`] when it cannot be read.
/// `h`: the file's headers when they were already read (default: read here).
pub fn xex_image(buf: &[u8], h: Option<&XexHeaders>) -> anyhow::Result<Vec<u8>> {
    let read;
    let h = match h {
        Some(h) => h,
        None => {
            read = read_xex_headers(buf)?;
            &read
        }
    };
    run_sync(Steps::new(image_work(buf, h)))
}

/// The game's title id and its XDBF block (achievements), from its executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XexTitleData {
    pub title_id: Option<String>,
    pub xdbf: Option<Vec<u8>>,
}

async fn title_data_work(buf: &[u8]) -> anyhow::Result<XexTitleData> {
    let h = read_xex_headers(buf)?;
    // The title's XDBF resource is named after its title id; any resource that is an XDBF block will do.
    let named = |r: &XexResource| h.title_id.as_deref() == Some(r.name.to_uppercase().as_str());
    let mut candidates: Vec<&XexResource> = h.resources.iter().collect();
    // Stable: the named one first, the others in the file's order.
    candidates.sort_by_key(|r| !named(r));
    if candidates.is_empty() {
        return Ok(XexTitleData {
            title_id: h.title_id.clone(),
            xdbf: None,
        });
    }
    let image = image_work(buf, &h).await?;
    for r in candidates {
        let start = r.address as i64 - h.image_base as i64;
        if start < 0 || start + r.size as i64 > image.len() as i64 || r.size < 4 {
            continue;
        }
        let data = &image[start as usize..start as usize + r.size as usize];
        if data[..4] == [0x58, 0x44, 0x42, 0x46] {
            return Ok(XexTitleData {
                title_id: h.title_id.clone(),
                xdbf: Some(data.to_vec()),
            });
        }
    }
    Ok(XexTitleData {
        title_id: h.title_id.clone(),
        xdbf: None,
    })
}

/// The game's title id and its XDBF block (achievements), from its executable, at once.
pub fn read_xex_title_data(buf: &[u8]) -> anyhow::Result<XexTitleData> {
    run_sync(Steps::new(title_data_work(buf)))
}

/// [`read_xex_title_data`] for the main process: the decryption and decompression give the executor a turn every few
/// megabytes, so reading a game's executable never holds up the windows, the overlay or IPC.
pub async fn read_xex_title_data_async(buf: &[u8]) -> anyhow::Result<XexTitleData> {
    run_async(Steps::new(title_data_work(buf)), None).await
}
