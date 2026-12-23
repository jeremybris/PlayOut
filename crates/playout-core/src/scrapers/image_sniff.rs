// Image header sniffing for the art pipeline (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.6): reads the
// first 64 KiB of a file and classifies it by its real dimensions, never by its name (Steam's `library_600x900.jpg`
// is 300x450 on disk and 444 of them are PNGs). No native module: JPEG SOF, PNG IHDR, WebP VP8/VP8L/VP8X, ICO, GIF.
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use playout_shared::types::ArtKind;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    #[serde(rename = "jpg")]
    Jpg,
    #[serde(rename = "png")]
    Png,
    #[serde(rename = "webp")]
    Webp,
    #[serde(rename = "ico")]
    Ico,
    #[serde(rename = "gif")]
    Gif,
}

impl ImageFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            ImageFormat::Jpg => "jpg",
            ImageFormat::Png => "png",
            ImageFormat::Webp => "webp",
            ImageFormat::Ico => "ico",
            ImageFormat::Gif => "gif",
        }
    }
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ImageFormat {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "jpg" => Ok(ImageFormat::Jpg),
            "png" => Ok(ImageFormat::Png),
            "webp" => Ok(ImageFormat::Webp),
            "ico" => Ok(ImageFormat::Ico),
            "gif" => Ok(ImageFormat::Gif),
            other => Err(anyhow::anyhow!("unknown ImageFormat: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImageInfo {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    /// PNG colour type 4 / 6, WebP VP8X alpha flag or VP8L alpha bit, ICO always.
    pub alpha: bool,
}

/// How well a sniffed image fits a kind: `good` passes the kind's rules, `small` is a cover under 600 px tall (Steam's
/// local 300x450; the full lane upgrades it), `fallback` is a 16:9 screenshot standing in for a hero. `None` = rejected.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArtQuality {
    #[serde(rename = "good")]
    Good,
    #[serde(rename = "small")]
    Small,
    #[serde(rename = "fallback")]
    Fallback,
}

impl ArtQuality {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArtQuality::Good => "good",
            ArtQuality::Small => "small",
            ArtQuality::Fallback => "fallback",
        }
    }
}

impl fmt::Display for ArtQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ArtQuality {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "good" => Ok(ArtQuality::Good),
            "small" => Ok(ArtQuality::Small),
            "fallback" => Ok(ArtQuality::Fallback),
            other => Err(anyhow::anyhow!("unknown ArtQuality: {other}")),
        }
    }
}

/// Bytes read per sniff: enough for any JPEG SOF behind an EXIF block and for every PNG / WebP / ICO header.
pub const SNIFF_BYTES: usize = 64 * 1024;

/// The largest side of an icon; Steam's 32x32 and Galaxy's 112x112 qualify, the Xbox app's 329x329 tiles do not.
const ICON_MAX: u32 = 256;

fn u16_be(buf: &[u8], at: usize) -> u32 {
    u32::from(u16::from_be_bytes([buf[at], buf[at + 1]]))
}

fn u16_le(buf: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([buf[at], buf[at + 1]]))
}

fn u24_le(buf: &[u8], at: usize) -> u32 {
    u32::from(buf[at]) | (u32::from(buf[at + 1]) << 8) | (u32::from(buf[at + 2]) << 16)
}

fn u32_be(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn u32_le(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn sniff_jpeg(buf: &[u8]) -> Option<ImageInfo> {
    let mut i = 2usize;
    // `i + 9 < len` keeps every read below (up to `i + 8`) inside the buffer.
    while i + 9 < buf.len() {
        if buf[i] != 0xff {
            i += 1;
            continue;
        }
        let marker = buf[i + 1];
        // Padding, SOI, RST0-7 and TEM markers carry no length field.
        if marker == 0xff {
            i += 1;
            continue;
        }
        if marker == 0xd8 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            i += 2;
            continue;
        }
        let length = u16_be(buf, i + 2) as usize;
        let is_sof =
            (0xc0..=0xcf).contains(&marker) && marker != 0xc4 && marker != 0xc8 && marker != 0xcc;
        if is_sof {
            return Some(ImageInfo {
                format: ImageFormat::Jpg,
                width: u16_be(buf, i + 7),
                height: u16_be(buf, i + 5),
                alpha: false,
            });
        }
        i += 2 + length;
    }
    None
}

fn sniff_webp(buf: &[u8]) -> Option<ImageInfo> {
    if buf.len() < 30 {
        return None;
    }
    let chunk = &buf[12..16];
    if chunk == b"VP8X" {
        return Some(ImageInfo {
            format: ImageFormat::Webp,
            width: 1 + u24_le(buf, 24),
            height: 1 + u24_le(buf, 27),
            alpha: (buf[20] & 0x10) != 0,
        });
    }
    if chunk == b"VP8L" {
        let bits = u32_le(buf, 21);
        return Some(ImageInfo {
            format: ImageFormat::Webp,
            width: 1 + (bits & 0x3fff),
            height: 1 + ((bits >> 14) & 0x3fff),
            alpha: ((bits >> 28) & 1) == 1,
        });
    }
    if chunk == b"VP8 " {
        return Some(ImageInfo {
            format: ImageFormat::Webp,
            width: u16_le(buf, 26) & 0x3fff,
            height: u16_le(buf, 28) & 0x3fff,
            alpha: false,
        });
    }
    None
}

/// Classify an image from its leading bytes (at most the first 64 KiB). Returns `None` for anything unrecognised.
pub fn sniff_buffer(buf: &[u8]) -> Option<ImageInfo> {
    if buf.len() < 10 {
        return None;
    }
    if buf[0] == 0x89 && &buf[1..4] == b"PNG" {
        if buf.len() < 26 {
            return None;
        }
        let colour_type = buf[25];
        return Some(ImageInfo {
            format: ImageFormat::Png,
            width: u32_be(buf, 16),
            height: u32_be(buf, 20),
            alpha: colour_type == 4 || colour_type == 6,
        });
    }
    if buf[0] == 0xff && buf[1] == 0xd8 {
        return sniff_jpeg(buf);
    }
    if &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
        return sniff_webp(buf);
    }
    // `buf.length >= 8` in the TS is always true here (the buffer has at least 10 bytes).
    if buf[0] == 0 && buf[1] == 0 && buf[2] == 1 && buf[3] == 0 {
        // ICO directory entry: a 0 byte means 256.
        let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        return Some(ImageInfo {
            format: ImageFormat::Ico,
            width: side(buf[6]),
            height: side(buf[7]),
            alpha: true,
        });
    }
    if &buf[0..3] == b"GIF" {
        return Some(ImageInfo {
            format: ImageFormat::Gif,
            width: u16_le(buf, 6),
            height: u16_le(buf, 8),
            alpha: false,
        });
    }
    None
}

/// First read per sniff: every PNG / WebP / ICO / GIF header and most JPEG SOFs sit inside it.
const FIRST_READ_BYTES: usize = 4 * 1024;

/// Read into `buf` from `position` until it is full or the file ends (Node's positional `handle.read`, which a
/// regular file answers in one go; tokio may hand the bytes over in pieces).
async fn read_at(
    file: &mut tokio::fs::File,
    buf: &mut [u8],
    position: u64,
) -> std::io::Result<usize> {
    file.seek(std::io::SeekFrom::Start(position)).await?;
    let mut total = 0usize;
    while total < buf.len() {
        let n = file.read(&mut buf[total..]).await?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

async fn sniff_file(path: &Path) -> std::io::Result<Option<ImageInfo>> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; FIRST_READ_BYTES];
    let first = read_at(&mut file, &mut buf, 0).await?;
    let info = sniff_buffer(&buf[..first]);
    if info.is_some() || first < FIRST_READ_BYTES || !(buf[0] == 0xff && buf[1] == 0xd8) {
        return Ok(info);
    }
    buf.resize(SNIFF_BYTES, 0);
    let rest = read_at(
        &mut file,
        &mut buf[FIRST_READ_BYTES..],
        FIRST_READ_BYTES as u64,
    )
    .await?;
    Ok(sniff_buffer(&buf[..FIRST_READ_BYTES + rest]))
}

/// Sniff a file on disk. Reads the first 4 KiB and, only for a JPEG whose SOF sits behind a large EXIF / ICC
/// block, up to 64 KiB (a 9,750-file run reads ~40 MB instead of ~1 GB). Returns `None` when the file is missing,
/// unreadable or not an image, so callers can treat "missing" and "not usable" alike.
pub async fn sniff_image(path: impl AsRef<Path>) -> Option<ImageInfo> {
    sniff_file(path.as_ref()).await.unwrap_or(None)
}

/// Quality rules of research §13.6, by ratio rather than exact pixels:
/// - cover: portrait, w/h in 0.60-0.75, h >= 400 (`small` under 600); a 460x215 header is never a cover
/// - hero: w >= 1200 and w/h >= 2.4; 16:9 at 1280+ wide is a `fallback` only
/// - logo: PNG / WebP with alpha at w >= 128 and h >= 32 (Steam's slot holds 360x360, 354x140 and 167x360
///   logos next to the 640x360 norm: 76 of the 4,687 on this PC are narrower than 400); an opaque `logo.png`
///   still passes at w >= 400, h <= w (94 Steam cases), which keeps the square 1000x1000 `7f` jpg out
/// - icon: square, side <= 256
/// - screenshot: landscape, w >= 640
pub fn accepts_kind(kind: ArtKind, info: &ImageInfo) -> Option<ArtQuality> {
    let (w, h) = (info.width, info.height);
    if !(w > 0 && h > 0) {
        return None;
    }
    let ratio = f64::from(w) / f64::from(h);
    match kind {
        ArtKind::Cover => {
            if !(0.6..=0.75).contains(&ratio) || h < 400 {
                return None;
            }
            Some(if h < 600 {
                ArtQuality::Small
            } else {
                ArtQuality::Good
            })
        }
        ArtKind::Hero => {
            if w < 1200 {
                return None;
            }
            if ratio >= 2.4 {
                return Some(ArtQuality::Good);
            }
            ((1.7..=1.8).contains(&ratio) && w >= 1280).then_some(ArtQuality::Fallback)
        }
        ArtKind::Logo => {
            let png_or_webp = matches!(info.format, ImageFormat::Png | ImageFormat::Webp);
            let transparent = png_or_webp && info.alpha;
            if transparent {
                return (w >= 128 && h >= 32).then_some(ArtQuality::Good);
            }
            if w < 400 || h > w {
                return None;
            }
            png_or_webp.then_some(ArtQuality::Good)
        }
        ArtKind::Icon => (w == h && w <= ICON_MAX).then_some(ArtQuality::Good),
        ArtKind::Screenshot => (ratio > 1.0 && w >= 640).then_some(ArtQuality::Good),
    }
}

/// What [`sniff_for_kind`] answers: the image and how well it fits the kind (TS: `{ info, quality }`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SniffedForKind {
    pub info: ImageInfo,
    pub quality: ArtQuality,
}

/// Sniff a file and apply the kind's rules in one go: the per-candidate check every local source makes.
pub async fn sniff_for_kind(path: impl AsRef<Path>, kind: ArtKind) -> Option<SniffedForKind> {
    let info = sniff_image(path).await?;
    let quality = accepts_kind(kind, &info)?;
    Some(SniffedForKind { info, quality })
}
