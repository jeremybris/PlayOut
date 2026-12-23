// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from PS5PKGTool (c) pearlxcore, GPL-3.0: PS5PKGTool.Core/Services/SonyPackageExtraction.cs.
//
//! Unpacks a package into a folder: the files are staged in a sibling folder, which is moved into place only when
//! every file is written, and removed when anything fails.

use std::io::Write;
use std::path::Path;
use std::rc::Rc;

use crate::dotnet::{
    checked_add, checked_i32, create_directory, directory_exists, get_full_path, is_null_or_white_space,
    is_path_rooted, move_directory, ordinal_ignore_case_key, Error, PResult, DIRECTORY_SEPARATOR,
};
use crate::game_file_system::{normalize_path, GameFileRecord, Ps5GameInfo, SonyPackageGameFileSystem};
use crate::sony_pkg_reader;

/// `SonyPackageExtractProgress`: the bytes written so far, the bytes of all files, and the file being written.
pub struct SonyPackageExtractProgress<'a> {
    pub completed_bytes: i64,
    pub total_bytes: i64,
    pub current_path: &'a str,
}

pub struct SonyPackageExtractResult {
    pub destination: String,
    pub file_count: i32,
    pub extracted_bytes: i64,
}

/// Unpacks `package_path` into `destination`, which must not exist. `progress` is told after every block written;
/// an error from it stops the extraction.
///
/// PORT-NOTE: the C# method is asynchronous with a cancellation token; the helper runs it to completion on its one
/// thread with a token that is never cancelled, so this is a plain call.
pub fn extract(
    package_path: &str,
    destination: &str,
    passcode: &str,
    progress: &mut dyn FnMut(SonyPackageExtractProgress<'_>) -> PResult<()>,
) -> PResult<SonyPackageExtractResult> {
    let output = get_full_path(destination)?;
    if directory_exists(&output) {
        return Err(Error::io(format!("The extraction destination already exists: {output}")));
    }
    let full_package = get_full_path(package_path)?;
    let package = sony_pkg_reader::read(&full_package, Some(passcode))?;
    let mut game = Ps5GameInfo { root_path: full_package, package: Some(Rc::new(package)) };
    let staging = format!("{output}.extracting.{}", uuid::Uuid::new_v4().simple());

    let outcome = extract_staged(&mut game, &staging, &output, progress);
    if outcome.is_err() && directory_exists(&staging) {
        // `try { Directory.Delete(staging, true); } catch (IOException) { }`
        if let Err(error) = std::fs::remove_dir_all(&staging) {
            let error = Error::from_io(error, Path::new(&staging));
            if !error.is_io() {
                return Err(error);
            }
        }
    }
    outcome
}

fn extract_staged(
    game: &mut Ps5GameInfo,
    staging: &str,
    output: &str,
    progress: &mut dyn FnMut(SonyPackageExtractProgress<'_>) -> PResult<()>,
) -> PResult<SonyPackageExtractResult> {
    create_directory(staging)?;
    let mut completed: i64 = 0;

    // Use the exact file set the file browser and the convert pipeline use: the inner PFS merged with the readable
    // CNT metadata (param.json, artwork, trophies, activities...), with the PFS's own flat-path/AFID index tables
    // excluded. Every readable file is written, and the internal tables never appear in the output.
    let files = SonyPackageGameFileSystem::open(game)?;
    let wanted: Vec<&GameFileRecord> = files.files.iter().filter(|file| !file.relative_path.is_empty()).collect();
    if wanted.is_empty() {
        return Err(Error::invalid_data(
            "The package does not expose any readable files (it may be retail or require a passcode).",
        ));
    }

    let mut total: i64 = 0;
    for file in &wanted {
        total = checked_add(total, file.size)?;
    }
    let file_count = wanted.len() as i32;
    let mut buffer = vec![0u8; 1024 * 1024];
    for file in &wanted {
        let relative = normalize_path(&file.relative_path);
        let target = resolve_contained_path(staging, &relative)?;
        let target_path = Path::new(&target);
        // `Directory.CreateDirectory(Path.GetDirectoryName(target)!)`: a contained path always has a folder.
        if let Some(parent) = target_path.parent() {
            create_directory(&parent.to_string_lossy())?;
        }
        let mut output_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target_path)
            .map_err(|error| Error::from_io(error, target_path))?;
        let mut input = files.open_read(&relative)?;
        let mut position: i64 = 0;
        while position < file.size {
            let take = checked_i32((buffer.len() as i64).min(file.size - position))? as usize;
            let read = input.read(&mut buffer[..take])?;
            if read == 0 {
                return Err(Error::end_of_stream(format!("Package file '{relative}' ended unexpectedly.")));
            }
            output_file.write_all(&buffer[..read]).map_err(|error| Error::from_io(error, target_path))?;
            position += read as i64;
            completed += read as i64;
            progress(SonyPackageExtractProgress {
                completed_bytes: completed,
                total_bytes: total,
                current_path: &relative,
            })?;
        }
    }
    drop(wanted);
    // Close the package before the folder moves into place.
    drop(files);

    move_directory(staging, output)?;
    Ok(SonyPackageExtractResult { destination: output.to_string(), file_count, extracted_bytes: completed })
}

/// `Path.Combine(root, relative)` for a relative path that is not rooted.
fn path_combine(root: &str, relative: &str) -> String {
    if relative.is_empty() {
        return root.to_string();
    }
    if root.is_empty() {
        return relative.to_string();
    }
    let ends_with_separator = root.ends_with('/') || (cfg!(windows) && (root.ends_with('\\') || root.ends_with(':')));
    if ends_with_separator {
        format!("{root}{relative}")
    } else {
        format!("{root}{DIRECTORY_SEPARATOR}{relative}")
    }
}

/// The path a package file is written to, refused when it would land outside the extraction folder.
fn resolve_contained_path(root: &str, relative: &str) -> PResult<String> {
    if is_null_or_white_space(Some(relative)) || is_path_rooted(relative) {
        return Err(Error::invalid_data("Package path is unsafe."));
    }
    let root_full = format!("{}{}", get_full_path(root)?, DIRECTORY_SEPARATOR);
    let target = get_full_path(&path_combine(root, &relative.replace('/', &DIRECTORY_SEPARATOR.to_string())))?;
    // `target.StartsWith(rootFull, StringComparison.OrdinalIgnoreCase)`
    if !ordinal_ignore_case_key(&target).starts_with(&ordinal_ignore_case_key(&root_full)) {
        return Err(Error::invalid_data("Package path escapes the extraction root."));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contained_paths_stay_inside_the_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap().to_string();
        let inside = resolve_contained_path(&root, "sce_sys/param.json").unwrap();
        let expected = Path::new(&root).join("sce_sys").join("param.json");
        assert_eq!(Path::new(&inside), expected.as_path());
        // A path that climbs back in is still inside.
        assert!(resolve_contained_path(&root, "a/../b.bin").is_ok());
    }

    #[test]
    fn escaping_and_rooted_paths_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap().to_string();
        for unsafe_path in ["", "   ", "/etc/passwd"] {
            assert_eq!(resolve_contained_path(&root, unsafe_path).unwrap_err().message, "Package path is unsafe.");
        }
        if cfg!(windows) {
            assert_eq!(resolve_contained_path(&root, "C:evil").unwrap_err().message, "Package path is unsafe.");
            assert_eq!(resolve_contained_path(&root, "\\evil").unwrap_err().message, "Package path is unsafe.");
        }
        for escaping in ["../evil.bin", "a/../../evil.bin"] {
            assert_eq!(
                resolve_contained_path(&root, escaping).unwrap_err().message,
                "Package path escapes the extraction root."
            );
        }
    }

    #[test]
    fn path_combine_adds_one_separator() {
        let separator = DIRECTORY_SEPARATOR;
        assert_eq!(path_combine("root", "a"), format!("root{separator}a"));
        assert_eq!(path_combine("root/", "a"), "root/a");
        assert_eq!(path_combine("root", ""), "root");
        assert_eq!(path_combine("", "a"), "a");
    }

    #[test]
    fn an_existing_destination_is_refused_before_the_package_is_read() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().to_str().unwrap();
        let mut progress = |_: SonyPackageExtractProgress<'_>| -> PResult<()> { Ok(()) };
        let error = extract("missing.pkg", destination, "00000000000000000000000000000000", &mut progress)
            .err()
            .unwrap();
        assert!(error.is_io());
        assert!(error.message.starts_with("The extraction destination already exists: "));
    }
}
