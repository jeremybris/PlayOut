//! What kind of image a path is, and opening it as one stream of sectors (XISOSharp's `XisoImageSource`).

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::*;
use crate::error::{HelperError, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageFormat {
    Iso,
    SplitIso,
    Ciso,
    SplitCiso,
    Cci,
    SplitCci,
    God,
    Zar,
    Stfs,
}

const STFS_NOT_SECTOR_IMAGE: &str = "STFS packages are not sector images; read or extract them with StfsSharp.StfsPackage, or convert them to an XISO with XisoReader.Rewrite or the CLI's convert verb.";

fn read_prefix(path: &Path, length: usize) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() < length as u64 {
        return Ok(None);
    }
    let mut data = vec![0u8; length];
    file.read_exact(&mut data)?;
    Ok(Some(data))
}

fn is_xcontent(header: &[u8]) -> bool {
    matches!(&header[..4], b"LIVE" | b"PIRS" | b"CON ")
}

/// A Games on Demand container: an XContent header file with its `<name>.data` folder of SVOD fragments.
/// The path may name either of the two.
fn is_god(path: &str) -> io::Result<bool> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let header_path = if Path::new(trimmed).is_dir() && trimmed.to_lowercase().ends_with(".data") {
        PathBuf::from(&trimmed[..trimmed.len() - 5])
    } else {
        PathBuf::from(trimmed)
    };
    let data_dir = PathBuf::from(format!("{}.data", header_path.display()));
    if !header_path.is_file() || !data_dir.is_dir() {
        return Ok(false);
    }
    let Some(header) = read_prefix(&header_path, 0x491)? else { return Ok(false) };
    if !is_xcontent(&header) {
        return Ok(false);
    }
    let content_type = be32(&header, 0x344);
    if content_type != 0x7000 && content_type != 0x4000 {
        return Ok(false);
    }
    if be32(&header, 0x3A9) != 1 {
        return Ok(false); // not an SVOD volume
    }
    let fragments = be32(&header, 0x39D);
    if !(1..=4096).contains(&fragments) {
        return Ok(false);
    }
    let blocks = header[0x392] as u32 | (header[0x393] as u32) << 8 | (header[0x394] as u32) << 16;
    if blocks == 0 {
        return Ok(false);
    }
    Ok((0..fragments).all(|index| data_dir.join(format!("Data{index:04}")).is_file()))
}

/// An STFS package holding a game (Arcade, indie or community game): a file tree, not a disc image.
fn is_stfs(path: &str) -> io::Result<bool> {
    if !Path::new(path).is_file() {
        return Ok(false);
    }
    let Some(header) = read_prefix(Path::new(path), 0x3AD)? else { return Ok(false) };
    if !is_xcontent(&header) || be32(&header, 0x3A9) != 0 {
        return Ok(false);
    }
    // PORT-NOTE: the three content types StfsSharp accepts (Xbox Live Arcade, indie game, community game),
    // by their XContent values.
    Ok(matches!(be32(&header, 0x344), 0x000D_0000 | 0x000E_0000 | 0x0200_0000))
}

pub fn is_split_iso(path: &str) -> bool {
    path.to_lowercase().ends_with(".1.iso")
}

fn split_iso_parts(path: &str) -> io::Result<Vec<PathBuf>> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let parts = ciso::discover_contiguous(&path[..path.len() - 6], &path[path.len() - 4..], "Split ISO")?;
    for (index, part) in parts.iter().enumerate() {
        let length = std::fs::metadata(part)?.len();
        if length == 0 {
            return Err(invalid(format!(
                "Split ISO part {} is empty (missing, truncated or mixed split parts?): '{}'.",
                index + 1,
                part.display()
            )));
        }
        if index + 1 < parts.len() && length % SECTOR_SIZE != 0 {
            return Err(invalid(format!(
                "Split ISO part {} length {length} is not sector-aligned (corrupt or mixed split parts): '{}'.",
                index + 1,
                part.display()
            )));
        }
    }
    Ok(parts)
}

fn detect_core(path: &str) -> io::Result<Option<ImageFormat>> {
    if path.trim().is_empty() {
        return Ok(None);
    }
    if is_god(path)? {
        return Ok(Some(ImageFormat::God));
    }
    if is_stfs(path)? {
        return Ok(Some(ImageFormat::Stfs));
    }
    let lower = path.to_lowercase();
    if lower.ends_with(".cso") {
        return Ok(ciso::try_detect(path)?
            .then_some(if ciso::is_split_path(path) { ImageFormat::SplitCiso } else { ImageFormat::Ciso }));
    }
    if lower.ends_with(".cci") {
        return Ok(cci::try_detect(path)?
            .then_some(if cci::is_split_path(path) { ImageFormat::SplitCci } else { ImageFormat::Cci }));
    }
    if lower.ends_with(".zar") {
        return Ok(zar::ZarReader::open(Path::new(path)).is_ok().then_some(ImageFormat::Zar));
    }
    if is_split_iso(path) {
        return Ok((!split_iso_parts(path)?.is_empty()).then_some(ImageFormat::SplitIso));
    }
    if !Path::new(path).is_file() {
        return Ok(None);
    }
    // No telling extension: a CSO or CCI is known by its first bytes.
    if let Some(start) = read_prefix(Path::new(path), 8)? {
        if le32(&start, 0) == ciso::CISO_MAGIC && le32(&start, 4) == 24 {
            return Ok(ciso::try_detect(path)?.then_some(ImageFormat::Ciso));
        }
        if le32(&start, 0) == cci::CCI_MAGIC && le32(&start, 4) == 32 {
            return Ok(cci::try_detect(path)?.then_some(ImageFormat::Cci));
        }
    }
    Ok(Some(ImageFormat::Iso))
}

/// The format of the image at `path`, or `None` when it is none this code reads. A set of split parts
/// that does not fit together is an error (it is named in the message), not a `None`.
pub fn try_detect(path: &str) -> Result<Option<ImageFormat>> {
    match detect_core(path) {
        Ok(format) => Ok(format),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(error.into()),
        Err(_) => Ok(None),
    }
}

/// Opens the image at `path` as one stream, whatever container it is in (`XisoImageSource.OpenRead`).
pub fn open_image_stream(path: &str) -> Result<Image> {
    let Some(format) = try_detect(path)? else {
        return Err(if path.is_empty() || !Path::new(path).exists() {
            HelperError::other("FileNotFoundException", format!("Image not found: {path}"))
        } else {
            HelperError::invalid_data(format!("Unsupported or invalid Xbox image: {path}"))
        });
    };
    match format {
        ImageFormat::Iso => Ok(Image::from_file(File::open(path)?)?),
        ImageFormat::SplitIso => {
            let mut files = Vec::new();
            for part in split_iso_parts(path)? {
                files.push(File::open(part)?);
            }
            let stream = ConcatStream::new(files)?;
            let length = stream.len();
            Ok(Image::new(Box::new(stream), length))
        }
        ImageFormat::Ciso | ImageFormat::SplitCiso => Ok(ciso::open(path)?),
        ImageFormat::Cci | ImageFormat::SplitCci => Ok(cci::open(path)?),
        ImageFormat::Stfs => Err(HelperError::other("NotSupportedException", STFS_NOT_SECTOR_IMAGE)),
        // NOT-PORTED: reading a Games on Demand container as a disc image (StfsSharp's SVOD block device)
        // and a ZArchive as a virtual XISO (XISOSharp's ZarBlockDevice). No command of the helper gets here:
        // each one refuses a GoD container by its kind, and handles a ZArchive through `zar` instead.
        ImageFormat::God => Err(HelperError::other(
            "NotSupportedException",
            format!("Games on Demand containers are not read as disc images by this helper: {path}"),
        )),
        ImageFormat::Zar => Err(HelperError::other(
            "NotSupportedException",
            format!("ZArchives are not read as disc images by this helper: {path}"),
        )),
    }
}
