//! Comparing a conversion's output with its source, file by file: the same folders and files, the same
//! sizes, and the same SHA-256 of every file (XISOSharp's `XisoValidator.ValidateConversion`).

use std::collections::HashMap;
use std::path::Path;

use super::reader::Xiso;
use super::zar::ZarReader;
use super::*;
use crate::error::{CancelToken, HelperError, Result};

/// One difference between source and output.
pub struct Issue {
    /// `MissingInOutput`, `ExtraInOutput`, `SizeMismatch` or `ChecksumMismatch`.
    pub kind: &'static str,
    pub path: String,
}

/// One side of the comparison: an image (any container) or a ZArchive.
enum Side {
    Image(Box<Xiso>),
    Zar(Box<ZarReader>),
}

/// The files of one side: path with a leading slash and size, keyed without regard to case. As in the
/// original's dictionary, the first spelling of a path stays its key and the last entry of that path wins.
#[derive(Default)]
struct Listing {
    files: HashMap<String, (String, u64)>,
    /// (key, path as first spelled) in listing order.
    order: Vec<(String, String)>,
}

impl Listing {
    fn add(&mut self, path: String, size: u64) {
        let key = names::ordinal_ignore_case_key(&path);
        if self.files.insert(key.clone(), (path.clone(), size)).is_none() {
            self.order.push((key, path));
        }
    }
}

impl Side {
    fn open(path: &str) -> Result<Side> {
        if path.to_lowercase().ends_with(".zar") {
            return Ok(Side::Zar(Box::new(ZarReader::open(Path::new(path))?)));
        }
        let image = source::open_image_stream(path)?;
        let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Side::Image(Box::new(Xiso::open(image, &name)?)))
    }

    fn listing(&mut self) -> Result<Listing> {
        let mut listing = Listing::default();
        match self {
            Side::Zar(reader) => {
                for entry in reader.list()? {
                    if !entry.is_directory {
                        listing.add(entry.path, entry.size);
                    }
                }
            }
            Side::Image(xiso) => collect_entries(xiso, "/", 0, &mut listing)?,
        }
        Ok(listing)
    }

    fn hash(&mut self, path: &str) -> Result<Option<[u8; 32]>> {
        match self {
            Side::Zar(reader) => reader.hash_file(path),
            Side::Image(xiso) => xiso.hash_file(path),
        }
    }
}

/// The files of an image, each folder's content right where the folder is listed (the original's
/// `CollectEntries`).
fn collect_entries(xiso: &mut Xiso, current: &str, depth: usize, listing: &mut Listing) -> Result<()> {
    if depth > MAX_TOC_DEPTH {
        return Err(HelperError::format(format!(
            "invalid TOC entry at '{current}': maximum directory depth {MAX_TOC_DEPTH} exceeded (possible directory cycle)."
        )));
    }
    for entry in xiso.list_directory(current)? {
        let path = format!("{}/{}", current.trim_end_matches('/'), entry.name);
        if entry.is_directory {
            collect_entries(xiso, &path, depth + 1, listing)?;
        } else {
            listing.add(path, entry.size as u64);
        }
    }
    Ok(())
}

/// The differences between the files of `source` and of `output` (both an image or a ZArchive): files
/// only - a folder shows through the files in it.
pub fn validate_conversion(source: &str, output: &str, cancel: &CancelToken) -> Result<Vec<Issue>> {
    let mut source_side = Side::open(source)?;
    let mut output_side = Side::open(output)?;
    let expected = source_side.listing()?;
    let actual = output_side.listing()?;
    let mut issues = Vec::new();

    for (key, path) in &expected.order {
        if !actual.files.contains_key(key) {
            issues.push(Issue { kind: "MissingInOutput", path: path.clone() });
        }
    }
    for (key, path) in &actual.order {
        if !expected.files.contains_key(key) {
            issues.push(Issue { kind: "ExtraInOutput", path: path.clone() });
        }
    }
    for (key, path) in &expected.order {
        cancel.check()?;
        let (source_path, size) = &expected.files[key];
        let Some((output_path, output_size)) = actual.files.get(key) else { continue };
        if size != output_size {
            issues.push(Issue { kind: "SizeMismatch", path: path.clone() });
        } else if *size > 0 {
            // a file one side cannot find by its path is not a checksum difference
            if let (Some(ours), Some(theirs)) = (source_side.hash(source_path)?, output_side.hash(output_path)?) {
                if ours != theirs {
                    issues.push(Issue { kind: "ChecksumMismatch", path: path.clone() });
                }
            }
        }
    }
    Ok(issues)
}
