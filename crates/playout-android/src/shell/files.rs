// The file methods of the shell (PlayOutBridge.java: fs.stat, fs.readdir, fs.readFile, fs.writeFile, fs.mkdir,
// fs.rm, fs.rename, fs.copyFile, fs.utimes), in Rust. They are plain java.io.File work in the original, which
// std::fs does as well from inside the app's process (the same paths, the same "All files access" permission), so
// they need no trip through JNI. Errors carry Node's codes and the shell's messages ("ENOENT: no such file or
// directory, '<path>'"), since callers tell them apart by code.
//
// fs.documentUri and fs.providerUri are not here: they need DocumentsContract and the app's FileProvider.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use super::http::decode_base64_lenient;
use crate::backend::native::{NativeDirEntry, NativeError, NativeFileType, NativeStat};

fn bridge_error(code: &str, message: String) -> NativeError {
    NativeError::new(code, format!("{code}: {message}"))
}

fn no_entry(path: &str) -> NativeError {
    bridge_error("ENOENT", format!("no such file or directory, '{path}'"))
}

/// An I/O failure as the shell reported it: FileNotFoundException -> ENOENT, SecurityException -> EACCES, anything
/// else EFAIL with the plain message.
pub(crate) fn io_error(err: &io::Error, path: &str) -> NativeError {
    match err.kind() {
        io::ErrorKind::NotFound => bridge_error("ENOENT", format!("{path} ({err})")),
        io::ErrorKind::PermissionDenied => bridge_error("EACCES", format!("{path} ({err})")),
        _ => NativeError::new("EFAIL", err.to_string()),
    }
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn stat(path: &str) -> Result<NativeStat, NativeError> {
    let meta = fs::metadata(path).map_err(|_| no_entry(path))?;
    Ok(NativeStat {
        type_: if meta.is_dir() {
            NativeFileType::Dir
        } else {
            NativeFileType::File
        },
        size: if meta.is_dir() { 0 } else { meta.len() as i64 },
        mtime_ms: mtime_ms(&meta),
    })
}

pub fn readdir(path: &str) -> Result<Vec<NativeDirEntry>, NativeError> {
    let meta = fs::metadata(path).map_err(|_| no_entry(path))?;
    if !meta.is_dir() {
        return Err(bridge_error(
            "ENOTDIR",
            format!("not a directory, '{path}'"),
        ));
    }
    let denied = || bridge_error("EACCES", format!("permission denied, '{path}'"));
    let mut out = Vec::new();
    for entry in fs::read_dir(path).map_err(|_| denied())? {
        let entry = entry.map_err(|_| denied())?;
        // File.isDirectory() follows links, as fs::metadata does; an entry that cannot be read counts as a file.
        let is_dir = fs::metadata(entry.path())
            .map(|m| m.is_dir())
            .unwrap_or(false);
        out.push(NativeDirEntry {
            name: entry.file_name().to_string_lossy().to_string(),
            type_: if is_dir {
                NativeFileType::Dir
            } else {
                NativeFileType::File
            },
        });
    }
    Ok(out)
}

/// The file's text ('utf8') or its bytes as base64; `offset` / `length` (-1: not given) read a part of it.
pub fn read_file(
    path: &str,
    encoding: &str,
    offset: i64,
    length: i64,
) -> Result<String, NativeError> {
    let meta = fs::metadata(path).map_err(|_| no_entry(path))?;
    if meta.is_dir() {
        return Err(bridge_error(
            "EISDIR",
            format!("illegal operation on a directory, '{path}'"),
        ));
    }
    let bytes = if offset >= 0 || length >= 0 {
        let from = offset.max(0);
        let wanted = if length < 0 { i64::MAX } else { length };
        let size = wanted.min(meta.len() as i64 - from).max(0) as usize;
        let mut bytes = vec![0u8; size];
        let mut file = fs::File::open(path).map_err(|err| io_error(&err, path))?;
        file.seek(SeekFrom::Start(from as u64))
            .map_err(|err| io_error(&err, path))?;
        file.read_exact(&mut bytes)
            .map_err(|err| io_error(&err, path))?;
        bytes
    } else {
        fs::read(path).map_err(|err| io_error(&err, path))?
    };
    if encoding == "utf8" {
        // new String(bytes, UTF_8): bytes that are not UTF-8 become U+FFFD.
        return Ok(String::from_utf8_lossy(&bytes).to_string());
    }
    Ok(STANDARD.encode(bytes))
}

pub fn write_file(path: &str, data: &str, encoding: &str, append: bool) -> Result<(), NativeError> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(no_entry(path));
        }
    }
    let bytes = if encoding == "utf8" {
        data.as_bytes().to_vec()
    } else {
        decode_base64_lenient(data)?
    };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append)
        .open(path)
        .map_err(|err| io_error(&err, path))?;
    file.write_all(&bytes).map_err(|err| io_error(&err, path))
}

pub fn mkdir(path: &str) -> Result<(), NativeError> {
    let dir = Path::new(path);
    if dir.is_dir() {
        return Ok(());
    }
    if fs::create_dir_all(dir).is_err() && !dir.is_dir() {
        return Err(bridge_error(
            "EACCES",
            format!("could not create the folder '{path}'"),
        ));
    }
    Ok(())
}

/// Delete a file or a whole folder; what cannot be deleted is left, without an error (File.delete()).
pub fn rm(path: &str) {
    fn delete_recursively(path: &Path) {
        // listFiles() follows a link to a folder and deletes below it too; a link is only unlinked here.
        let is_real_dir = fs::symlink_metadata(path)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if is_real_dir {
            if let Ok(children) = fs::read_dir(path) {
                for child in children.flatten() {
                    delete_recursively(&child.path());
                }
            }
            let _ = fs::remove_dir(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
    delete_recursively(Path::new(path));
}

pub fn rename(from: &str, to: &str) -> Result<(), NativeError> {
    let a = Path::new(from);
    if !a.exists() {
        return Err(no_entry(from));
    }
    if fs::rename(a, to).is_ok() {
        return Ok(());
    }
    // Across volumes (or over an existing file on some file systems): copy, then delete.
    if a.is_dir() {
        return Err(bridge_error(
            "EXDEV",
            format!("cannot move the folder '{from}'"),
        ));
    }
    copy_file(from, to)?;
    let _ = fs::remove_file(a);
    Ok(())
}

pub fn copy_file(from: &str, to: &str) -> Result<(), NativeError> {
    if !Path::new(from).exists() {
        return Err(no_entry(from));
    }
    let mut input = fs::File::open(from).map_err(|err| io_error(&err, from))?;
    let mut output = fs::File::create(to).map_err(|err| io_error(&err, to))?;
    io::copy(&mut input, &mut output).map_err(|err| io_error(&err, to))?;
    Ok(())
}

/// Set the file's modification time; a file that is not there or cannot be changed is left (setLastModified's
/// result was ignored).
pub fn utimes(path: &str, mtime_ms: i64) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_millis(mtime_ms.max(0) as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(dir: &tempfile::TempDir, name: &str) -> String {
        dir.path().join(name).to_string_lossy().to_string()
    }

    #[test]
    fn files_and_folders_are_described_as_the_shell_describes_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = p(&dir, "a.txt");
        write_file(&file, "héllo", "utf8", false).unwrap();
        write_file(&file, " again", "utf8", true).unwrap();
        assert_eq!(read_file(&file, "utf8", -1, -1).unwrap(), "héllo again");
        let s = stat(&file).unwrap();
        assert_eq!(
            (s.type_, s.size),
            (NativeFileType::File, "héllo again".len() as i64)
        );
        let d = stat(&dir.path().to_string_lossy()).unwrap();
        assert_eq!((d.type_, d.size), (NativeFileType::Dir, 0));
        // A part of the file, as base64; a length past the end stops at the end.
        assert_eq!(
            STANDARD
                .decode(read_file(&file, "base64", 1, 3).unwrap())
                .unwrap(),
            "héllo again".as_bytes()[1..4]
        );
        assert_eq!(
            STANDARD
                .decode(read_file(&file, "base64", 8, 100).unwrap())
                .unwrap(),
            b"gain"
        );
        assert_eq!(read_file(&file, "base64", 100, -1).unwrap(), "");
        // base64 in.
        let bin = p(&dir, "b.bin");
        write_file(&bin, &STANDARD.encode([0u8, 255, 7]), "base64", false).unwrap();
        assert_eq!(
            STANDARD
                .decode(read_file(&bin, "base64", -1, -1).unwrap())
                .unwrap(),
            [0, 255, 7]
        );
        let mut names: Vec<String> = readdir(&dir.path().to_string_lossy())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, ["a.txt", "b.bin"]);
    }

    #[test]
    fn failures_carry_node_s_codes() {
        let dir = tempfile::tempdir().unwrap();
        let missing = p(&dir, "missing");
        let err = stat(&missing).unwrap_err();
        assert_eq!(err.code, "ENOENT");
        assert_eq!(
            err.message,
            format!("ENOENT: no such file or directory, '{missing}'")
        );
        assert_eq!(readdir(&missing).unwrap_err().code, "ENOENT");
        assert_eq!(
            read_file(&missing, "utf8", -1, -1).unwrap_err().code,
            "ENOENT"
        );
        assert_eq!(
            copy_file(&missing, &p(&dir, "x")).unwrap_err().code,
            "ENOENT"
        );
        assert_eq!(rename(&missing, &p(&dir, "x")).unwrap_err().code, "ENOENT");
        // Writing into a folder that is not there.
        assert_eq!(
            write_file(&p(&dir, "no/such/file"), "x", "utf8", false)
                .unwrap_err()
                .code,
            "ENOENT"
        );
        let file = p(&dir, "f");
        write_file(&file, "x", "utf8", false).unwrap();
        assert_eq!(readdir(&file).unwrap_err().code, "ENOTDIR");
        assert_eq!(
            read_file(&dir.path().to_string_lossy(), "utf8", -1, -1)
                .unwrap_err()
                .code,
            "EISDIR"
        );
    }

    #[test]
    fn folders_are_made_moved_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let deep = p(&dir, "a/b/c");
        mkdir(&deep).unwrap();
        mkdir(&deep).unwrap();
        let file = format!("{deep}/f.txt");
        write_file(&file, "x", "utf8", false).unwrap();
        copy_file(&file, &format!("{deep}/g.txt")).unwrap();
        rename(&format!("{deep}/g.txt"), &format!("{deep}/h.txt")).unwrap();
        assert!(stat(&format!("{deep}/g.txt")).is_err());
        utimes(&format!("{deep}/h.txt"), 1_700_000_000_000);
        assert_eq!(
            stat(&format!("{deep}/h.txt")).unwrap().mtime_ms,
            1_700_000_000_000
        );
        utimes(&p(&dir, "missing"), 5);
        rm(&p(&dir, "a"));
        assert!(stat(&p(&dir, "a")).is_err());
        rm(&p(&dir, "a"));
    }
}
