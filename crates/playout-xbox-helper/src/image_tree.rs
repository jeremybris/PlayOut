//! Walks the file trees of images (through a seekable image stream, so plain/Redump ISO, CSO, CCI and CHD
//! all work the same way), ZArchives and host folders, and hashes their files, for the post-conversion checks.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{HelperError, Result};
use crate::xiso::MAX_TOC_DEPTH;
use crate::xiso::names::{resolve_extraction_name, UsedNames};
use crate::xiso::reader::Xiso;
use crate::xiso::zar::ZarReader;

/// One file of an image or folder tree: forward-slash path from the root, size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeFile {
    pub path: String,
    pub size: u64,
}

/// One entry of an image or archive tree, folders included (size 0 for a folder).
#[derive(Clone, Debug)]
pub struct TreeEntry {
    pub path: String,
    pub is_directory: bool,
    pub size: u64,
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn from_image(xiso: &mut Xiso) -> Result<Vec<TreeFile>> {
    Ok(entries_of_image(xiso)?
        .into_iter()
        .filter(|e| !e.is_directory)
        .map(|e| TreeFile { path: e.path, size: e.size })
        .collect())
}

/// Every entry (folders too) of an image, each folder's entries in listing order, parents first.
pub fn entries_of_image(xiso: &mut Xiso) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pending = vec![("/".to_string(), xiso.volume.root_sector, xiso.volume.root_size, 0usize)];
    while let Some((dir, sector, size, depth)) = pending.pop() {
        // PORT-NOTE: the original has no limit here and walks a directory that leads back to one above it
        // until memory runs out; this refuses such an image with the message its other walks give.
        if depth > MAX_TOC_DEPTH {
            return Err(HelperError::format(format!(
                "invalid TOC entry at '{dir}': maximum directory depth {MAX_TOC_DEPTH} exceeded (possible directory cycle)."
            )));
        }
        // PORT-NOTE: a folder is read where its own entry says it is; the original looked every folder up
        // again by its path from the root, which gives the same table unless two folders share a name.
        for entry in xiso.read_table(sector, size, &dir)? {
            let path = join(&dir, &entry.name);
            entries.push(TreeEntry {
                path: path.clone(),
                is_directory: entry.is_directory,
                size: if entry.is_directory { 0 } else { entry.size as u64 },
            });
            if entry.is_directory {
                pending.push((path, entry.start_sector, entry.size, depth + 1));
            }
        }
    }
    Ok(entries)
}

/// Every entry (folders too) of a ZArchive, in its listing order.
pub fn entries_of_zar(reader: &ZarReader) -> Result<Vec<TreeEntry>> {
    Ok(reader
        .list()?
        .into_iter()
        .map(|e| TreeEntry {
            path: format!("/{}", e.path.trim_matches('/')),
            is_directory: e.is_directory,
            size: if e.is_directory { 0 } else { e.size },
        })
        .collect())
}

/// A source file and the host path (relative to the extraction folder) it lands at.
pub struct Extracted {
    pub file: TreeFile,
    pub host_relative: String,
}

/// Where each file of a source tree lands when it is extracted: every path component goes through the
/// extraction-name resolver (unsafe characters replaced, `~N` on a collision within its folder), folder by
/// folder in listing order as the extractor walks them. The count is of the components whose name actually
/// changed (a renamed folder once).
pub fn map_for_extract(entries: &[TreeEntry]) -> (Vec<Extracted>, usize) {
    struct Mapper {
        used: HashMap<String, UsedNames>,
        host: HashMap<String, String>,
        renamed: usize,
    }

    impl Mapper {
        fn resolve(&mut self, path: &str) -> String {
            if let Some(known) = self.host.get(path) {
                return known.clone();
            }
            let cut = path.rfind('/').unwrap_or(0);
            let parent = if cut == 0 { "/" } else { &path[..cut] };
            let parent_host = self.resolve(parent);
            let name = &path[cut + 1..];
            let names = self.used.entry(parent.to_string()).or_default();
            let resolved = resolve_extraction_name(name, names);
            if resolved != name {
                self.renamed += 1;
            }
            let mapped = if parent_host.is_empty() {
                resolved
            } else {
                format!("{parent_host}{}{resolved}", std::path::MAIN_SEPARATOR)
            };
            self.host.insert(path.to_string(), mapped.clone());
            mapped
        }
    }

    let mut mapper = Mapper { used: HashMap::new(), host: HashMap::new(), renamed: 0 };
    mapper.host.insert("/".to_string(), String::new());
    let mut files = Vec::new();
    for entry in entries {
        let mapped = mapper.resolve(&entry.path);
        if !entry.is_directory {
            files.push(Extracted { file: TreeFile { path: entry.path.clone(), size: entry.size }, host_relative: mapped });
        }
    }
    (files, mapper.renamed)
}

pub fn from_zar(reader: &ZarReader) -> Result<Vec<TreeFile>> {
    Ok(reader.list()?.into_iter().filter(|e| !e.is_directory).map(|e| TreeFile { path: e.path, size: e.size }).collect())
}

/// Every file under `root`, a folder's own files before those of its subfolders.
pub fn from_folder(root: &Path) -> Result<Vec<TreeFile>> {
    let mut files = Vec::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = pending.pop() {
        let mut folders = Vec::new();
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{prefix}/{name}");
            let meta = fs::metadata(entry.path())?;
            if meta.is_dir() {
                folders.push((entry.path(), path));
            } else {
                files.push(TreeFile { path, size: meta.len() });
            }
        }
        pending.extend(folders.into_iter().rev());
    }
    Ok(files)
}

pub fn total_bytes(files: &[TreeFile]) -> u64 {
    files.iter().map(|f| f.size).sum()
}

pub fn hash_host(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().into())
}

/// The host path of a tree path ("/a/b") under `root`.
pub fn host_path(root: &Path, tree_path: &str) -> std::path::PathBuf {
    let mut path = root.to_path_buf();
    for part in tree_path.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
    }
    path
}

/// Compares two trees by path (case-insensitive, as XDVDFS and ZArchive are) and size. Returns the
/// differences, at most `limit` of them.
pub fn compare(expected: &[TreeFile], actual: &[TreeFile], limit: usize) -> Vec<String> {
    let mut problems = Vec::new();
    // key -> the file, with the keys in the order they came (what the extras are reported in)
    let mut by_path: HashMap<String, TreeFile> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for file in actual {
        let key = file.path.to_uppercase();
        match by_path.get_mut(&key) {
            Some(known) => known.size = file.size,
            None => {
                by_path.insert(key.clone(), file.clone());
                order.push(key);
            }
        }
    }
    for file in expected {
        if problems.len() >= limit {
            break;
        }
        match by_path.remove(&file.path.to_uppercase()) {
            None => problems.push(format!("missing {}", file.path)),
            Some(found) if found.size != file.size => {
                problems.push(format!("size differs {}: {} vs {}", file.path, file.size, found.size))
            }
            Some(_) => {}
        }
    }
    for key in order {
        if problems.len() >= limit {
            break;
        }
        if let Some(extra) = by_path.get(&key) {
            problems.push(format!("unexpected {}", extra.path));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64) -> TreeFile {
        TreeFile { path: path.to_string(), size }
    }

    #[test]
    fn compare_reports_missing_resized_and_unexpected_files() {
        let expected = [file("/a.txt", 1), file("/Dir/b.bin", 2), file("/c", 3)];
        let actual = [file("/A.TXT", 1), file("/dir/b.bin", 5), file("/extra", 0)];
        assert_eq!(
            compare(&expected, &actual, 20),
            vec!["size differs /Dir/b.bin: 2 vs 5", "missing /c", "unexpected /extra"]
        );
        assert_eq!(compare(&expected, &actual, 1).len(), 1);
        assert!(compare(&expected, &expected, 20).is_empty());
    }

    #[test]
    fn extraction_names_are_mapped_folder_by_folder() {
        let entries = [
            TreeEntry { path: "/Media".into(), is_directory: true, size: 0 },
            TreeEntry { path: "/a.txt".into(), is_directory: false, size: 1 },
            TreeEntry { path: "/A.TXT".into(), is_directory: false, size: 2 },
            TreeEntry { path: "/Media/x.bin".into(), is_directory: false, size: 3 },
        ];
        let (files, renamed) = map_for_extract(&entries);
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(renamed, 1);
        assert_eq!(files[0].host_relative, "a.txt");
        assert_eq!(files[1].host_relative, "A~1.TXT");
        assert_eq!(files[2].host_relative, format!("Media{sep}x.bin"));
    }
}
