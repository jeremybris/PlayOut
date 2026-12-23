// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from PS5PKGTool (c) pearlxcore, GPL-3.0: PS5PKGTool.Core/Services/GameFileSystem.cs (the Sony package
// file system; the folder, FFPFSC, FFPKG and filesystem-image sources are other programs' formats).
//
//! The files of a PS5 package as one flat list: the inner PFS merged with the readable CNT metadata (param.json,
//! artwork, trophies, activities...), which is the file set PS5PKGTool's file browser, Extract and Convert all use.

use std::collections::HashMap;
use std::rc::Rc;

use crate::dotnet::{
    checked_add, checked_i32, checked_i64_from_u64, get_full_path, ordinal_ignore_case_key, Error, MemoryStream,
    PResult, PackageFile, ReadStream,
};
use crate::sony_engine_package_access::SonyEnginePackageAccess;
use crate::sony_pkg_models::{SonyPfsAccessState, SonyPkgSummary};
use crate::sony_pkg_reader;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameFileRecord {
    pub relative_path: String,
    pub size: i64,
    pub origin: &'static str,
}

/// The game a file system is opened for.
///
/// PORT-NOTE: `Ps5GameInfo` describes every kind of source PS5PKGTool lists (folders, images, packages). The helper
/// only ever opens a Sony package, so only the two fields that path reads are here.
pub struct Ps5GameInfo {
    pub root_path: String,
    pub package: Option<Rc<SonyPkgSummary>>,
}

/// `GameFileSystem.NormalizePath`.
pub fn normalize_path(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_string()
}

/// A `Dictionary<string, T>(StringComparer.OrdinalIgnoreCase)`: keys compare ignoring case, the first spelling of a
/// key is kept, and entries enumerate in the order they were added.
struct OrdinalMap<T> {
    entries: Vec<(String, T)>,
    index: HashMap<Vec<u16>, usize>,
}

impl<T> OrdinalMap<T> {
    fn new() -> Self {
        Self { entries: Vec::new(), index: HashMap::new() }
    }

    fn get(&self, key: &str) -> Option<&T> {
        self.index.get(&ordinal_ignore_case_key(key)).map(|&at| &self.entries[at].1)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.index.contains_key(&ordinal_ignore_case_key(key))
    }

    /// `map[key] = value`.
    fn set(&mut self, key: &str, value: T) {
        match self.index.get(&ordinal_ignore_case_key(key)) {
            Some(&at) => self.entries[at].1 = value,
            None => {
                self.index.insert(ordinal_ignore_case_key(key), self.entries.len());
                self.entries.push((key.to_string(), value));
            }
        }
    }

    /// `map.TryAdd(key, value)`.
    fn try_add(&mut self, key: &str, value: T) {
        if !self.contains_key(key) {
            self.set(key, value);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    offset: i64,
    length: i64,
}

// The inner image's super-root carries the PFS's own flat-path and AFID index tables next to the "uroot" content
// directory. They are filesystem structure rather than game content, so they stay out of `files`, which is what the
// extractor iterates. Direct reads still resolve them through the engine. Their names are reserved by the format and
// only ever appear as root-level entries, so a name match at the root cannot hide real content that lives under
// uroot.
const PFS_INTERNAL_TABLES: [&str; 3] = ["inode_flat_path_table", "apr_flat_path_table", "afid_to_ino_table"];

fn is_pfs_internal_table(relative_path: &str) -> bool {
    !relative_path.contains('/')
        && PFS_INTERNAL_TABLES.iter().any(|name| crate::dotnet::equals_ordinal_ignore_case(name, relative_path))
}

pub struct SonyPackageGameFileSystem {
    path: String,
    segments: OrdinalMap<Vec<Segment>>,
    engine: Option<Rc<SonyEnginePackageAccess>>,
    cnt_entries: Option<OrdinalMap<(u32, i64)>>,
    /// The package's files, sorted by path ignoring case.
    pub files: Vec<GameFileRecord>,
}

impl SonyPackageGameFileSystem {
    pub fn open(game: &mut Ps5GameInfo) -> PResult<Self> {
        let path = get_full_path(&game.root_path)?;
        let package = resolve_sony_package(game, &path)?;
        let mut segments: OrdinalMap<Vec<Segment>> = OrdinalMap::new();

        if let Some(engine) = package.nested_pfs.as_ref().and_then(|pfs| pfs.engine_access.clone()) {
            // Always expose the plaintext CNT content entries (param.json, param.sfo, artwork, trophies,
            // activities...). Real packages keep these in the CNT container rather than the inner PFS, so hiding them
            // whenever the inner image decodes would drop metadata, artwork, and trophies. The inner PFS wins for any
            // path present in both.
            let inner_files: Vec<_> = engine.files().cloned().collect();
            if let Some(decode_error) = engine.decode_error() {
                return Err(Error::invalid_data(if engine.decode_unsupported() {
                    format!("This package uses a format this build does not support yet: {decode_error}")
                } else {
                    format!("Package contents could not be decoded: {decode_error}")
                }));
            }
            let has_inner_tree = !inner_files.is_empty();

            let mut cnt_entries: OrdinalMap<(u32, i64)> = OrdinalMap::new();
            for (id, entry_path, size) in engine.list_readable_entries() {
                let relative = normalize_path(&entry_path);
                if relative.is_empty() {
                    continue;
                }
                // When a real inner tree is present, merge only logical content paths (for example sce_sys/...); the
                // container's internal bookkeeping entries (digests, entry-keys, image-key, metas...) are not files
                // of the game. Without an inner tree the CNT is the only source, so everything readable is kept.
                if has_inner_tree && !relative.contains('/') {
                    continue;
                }
                cnt_entries.set(&relative, (id, size));
            }

            let mut records: OrdinalMap<(i64, &'static str)> = OrdinalMap::new();
            for file in &inner_files {
                let relative = normalize_path(&engine.to_relative_path(file));
                if !relative.is_empty() && !is_pfs_internal_table(&relative) {
                    records.set(&relative, (file.size, "PFS"));
                }
            }
            for (key, (_, size)) in &cnt_entries.entries {
                records.try_add(key, (*size, "CNT"));
            }

            let files = sorted_records(
                records
                    .entries
                    .into_iter()
                    .map(|(relative_path, (size, origin))| GameFileRecord { relative_path, size, origin })
                    .collect(),
            );
            return Ok(Self { path, segments, engine: Some(engine), cnt_entries: Some(cnt_entries), files });
        }

        if package.nested_pfs.as_ref().is_some_and(|pfs| pfs.access_state == SonyPfsAccessState::PlaintextIndexed) {
            // PORT-NOTE: here the C# lists `NestedPfs.Files` with their extents and crypto context. No reader in this
            // program fills that list (a PlaintextIndexed summary always comes with its engine access and is handled
            // above), so there is nothing to add.
        } else {
            for entry in package.entries.iter().filter(|entry| !entry.is_encrypted()) {
                let entry_path = normalize_path(&entry.display_name());
                if entry_path.is_empty() || segments.contains_key(&entry_path) || is_pfs_internal_table(&entry_path) {
                    continue;
                }
                let offset =
                    checked_add(checked_i64_from_u64(package.embedded_cnt_offset)?, i64::from(entry.data_offset))?;
                segments.set(&entry_path, vec![Segment { offset, length: i64::from(entry.data_size) }]);
            }
        }

        let mut records = Vec::new();
        for (relative_path, file_segments) in &segments.entries {
            let mut size: i64 = 0;
            for segment in file_segments {
                size = checked_add(size, segment.length)?;
            }
            records.push(GameFileRecord { relative_path: relative_path.clone(), size, origin: "CNT" });
        }
        Ok(Self { path, segments, engine: None, cnt_entries: None, files: sorted_records(records) })
    }

    #[allow(dead_code)] // part of the file system's interface; the extractor opens what `files` lists
    pub fn file_exists(&self, relative_path: &str) -> bool {
        let normalized = normalize_path(relative_path);
        if self.engine.as_ref().is_some_and(|engine| engine.try_find_file(&normalized).is_some()) {
            return true;
        }
        if self.cnt_entries.as_ref().is_some_and(|entries| entries.contains_key(&normalized)) {
            return true;
        }
        self.segments.contains_key(&normalized)
    }

    pub fn open_read(&self, relative_path: &str) -> PResult<Box<dyn ReadStream + '_>> {
        let normalized = normalize_path(relative_path);
        if let Some(engine) = &self.engine {
            if let Some(entry) = engine.try_find_file(&normalized) {
                return Ok(Box::new(engine.open_inner_file(entry)?));
            }
            if let Some(&(id, _)) = self.cnt_entries.as_ref().and_then(|entries| entries.get(&normalized)) {
                return Ok(Box::new(MemoryStream::owned(engine.read_cnt_entry(id, None)?)));
            }
            return Err(Error::file_not_found("The selected package file was not found or is encrypted."));
        }
        let Some(file_segments) = self.segments.get(&normalized) else {
            return Err(Error::file_not_found("The selected package file was not found or is encrypted."));
        };
        let source = PackageFile::open(&self.path)?;
        Ok(Box::new(SegmentedReadStream::new(source, file_segments.clone())?))
    }
}

/// `.OrderBy(file => file.RelativePath, StringComparer.OrdinalIgnoreCase)` (a stable sort).
fn sorted_records(mut records: Vec<GameFileRecord>) -> Vec<GameFileRecord> {
    records.sort_by_cached_key(|record| ordinal_ignore_case_key(&record.relative_path));
    records
}

fn resolve_sony_package(game: &mut Ps5GameInfo, path: &str) -> PResult<Rc<SonyPkgSummary>> {
    // A package description without a live engine access cannot serve inner reads, so the package is opened again.
    if let Some(cached) = &game.package {
        if cached.nested_pfs.as_ref().is_none_or(|pfs| pfs.engine_access.is_some()) {
            return Ok(Rc::clone(cached));
        }
    }
    let fresh = Rc::new(sony_pkg_reader::read(path, None)?);
    game.package = Some(Rc::clone(&fresh));
    Ok(fresh)
}

/// A file made of byte ranges of the package, read as one stream.
///
/// PORT-NOTE: the C# stream can also decrypt its ranges with a PFS crypto context. Nothing in this program builds
/// such a context (see `SonyPfsSummary`), so only the plain ranges are here.
struct SegmentedReadStream {
    source: PackageFile,
    segments: Vec<Segment>,
    starts: Vec<i64>,
    length: i64,
    position: i64,
}

impl SegmentedReadStream {
    fn new(source: PackageFile, segments: Vec<Segment>) -> PResult<Self> {
        let mut starts = Vec::with_capacity(segments.len());
        let mut length: i64 = 0;
        for segment in &segments {
            if segment.offset < 0 || segment.length < 0 {
                return Err(Error::invalid_data("A package file extent is invalid."));
            }
            starts.push(length);
            length = checked_add(length, segment.length)?;
        }
        Ok(Self { source, segments, starts, length, position: 0 })
    }

    /// `Array.BinarySearch(_starts, position)`: the index of a segment starting at `position`, else the one before
    /// where it would go.
    fn find_segment(&self, position: i64) -> i64 {
        let mut low: i64 = 0;
        let mut high: i64 = self.starts.len() as i64 - 1;
        while low <= high {
            let middle = low + ((high - low) >> 1);
            let start = self.starts[middle as usize];
            if start == position {
                return middle;
            }
            if start < position {
                low = middle + 1;
            } else {
                high = middle - 1;
            }
        }
        low - 1
    }
}

impl ReadStream for SegmentedReadStream {
    fn length(&self) -> i64 {
        self.length
    }

    fn set_position(&mut self, position: i64) -> PResult<()> {
        if position < 0 {
            return Err(Error::io("Cannot seek before the start of the package file."));
        }
        self.position = position;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize> {
        if self.position >= self.length || buffer.is_empty() {
            return Ok(0);
        }
        let mut total: usize = 0;
        while total < buffer.len() && self.position < self.length {
            let index = self.find_segment(self.position);
            let Some(segment) = usize::try_from(index).ok().and_then(|at| self.segments.get(at)).copied() else {
                return Err(Error::index_out_of_range());
            };
            let within = self.position - self.starts[index as usize];
            let wanted = checked_i32(((buffer.len() - total) as i64).min(segment.length - within))?;
            let from = checked_add(segment.offset, within)?;
            let read = self.source.read_at(from, &mut buffer[total..total + wanted.max(0) as usize])?;
            if read == 0 {
                return Err(Error::end_of_stream("The package file extent ended unexpectedly."));
            }
            total += read;
            self.position += read as i64;
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_trims_separators() {
        assert_eq!(normalize_path("\\sce_sys\\param.json/"), "sce_sys/param.json");
        assert_eq!(normalize_path("///"), "");
        assert_eq!(normalize_path("a//b"), "a//b");
    }

    #[test]
    fn internal_tables_are_recognized_at_the_root_only() {
        assert!(is_pfs_internal_table("inode_flat_path_table"));
        assert!(is_pfs_internal_table("AFID_TO_INO_TABLE"));
        assert!(!is_pfs_internal_table("data/inode_flat_path_table"));
        assert!(!is_pfs_internal_table("eboot.bin"));
    }

    #[test]
    fn the_map_ignores_case_and_keeps_the_first_spelling_and_order() {
        let mut map: OrdinalMap<i32> = OrdinalMap::new();
        map.set("Sce_Sys/Param.json", 1);
        map.set("eboot.bin", 2);
        map.set("SCE_SYS/PARAM.JSON", 3);
        map.try_add("EBOOT.BIN", 4);
        map.try_add("new", 5);
        let entries: Vec<(&str, i32)> = map.entries.iter().map(|(key, value)| (key.as_str(), *value)).collect();
        assert_eq!(entries, vec![("Sce_Sys/Param.json", 3), ("eboot.bin", 2), ("new", 5)]);
        assert_eq!(map.get("sce_sys/param.JSON"), Some(&3));
        assert!(!map.contains_key("missing"));
    }

    #[test]
    fn records_sort_by_path_ignoring_case() {
        let record = |path: &str| GameFileRecord { relative_path: path.to_string(), size: 0, origin: "PFS" };
        let sorted = sorted_records(vec![record("b"), record("_x"), record("A"), record("a/b"), record("Z")]);
        let order: Vec<&str> = sorted.iter().map(|r| r.relative_path.as_str()).collect();
        // Upper-cased ordinal order: "A" < "A/B" < "B" < "Z" < "_X".
        assert_eq!(order, vec!["A", "a/b", "b", "Z", "_x"]);
    }

    #[test]
    fn segment_search_follows_the_dotnet_binary_search() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("data.bin");
        std::fs::write(&path, (0..=255u8).collect::<Vec<u8>>()).unwrap();
        let source = PackageFile::open(path.to_str().unwrap()).unwrap();
        let segments = vec![Segment { offset: 10, length: 4 }, Segment { offset: 100, length: 6 }];
        let mut stream = SegmentedReadStream::new(source, segments).unwrap();
        assert_eq!(stream.length(), 10);
        let mut buffer = [0u8; 32];
        assert_eq!(stream.read(&mut buffer).unwrap(), 10);
        assert_eq!(&buffer[..10], &[10, 11, 12, 13, 100, 101, 102, 103, 104, 105]);
        assert_eq!(stream.read(&mut buffer).unwrap(), 0);
        stream.set_position(3).unwrap();
        assert_eq!(stream.read(&mut buffer[..3]).unwrap(), 3);
        assert_eq!(&buffer[..3], &[13, 100, 101]);
    }

    #[test]
    fn a_segment_past_the_end_of_the_file_ends_the_stream_with_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("data.bin");
        std::fs::write(&path, [1u8, 2, 3]).unwrap();
        let source = PackageFile::open(path.to_str().unwrap()).unwrap();
        let mut stream = SegmentedReadStream::new(source, vec![Segment { offset: 2, length: 8 }]).unwrap();
        let mut buffer = [0u8; 8];
        let error = stream.read(&mut buffer).unwrap_err();
        assert_eq!(error.message, "The package file extent ended unexpectedly.");
    }
}
