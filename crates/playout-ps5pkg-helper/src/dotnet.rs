// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
//
//! The .NET behaviour the original helper's output depends on.
//!
//! The C# code tells failures apart by exception type (`catch (InvalidDataException)`, `ex is IOException or
//! ArgumentException`, ...) and prints `ex.Message`, so the port keeps both: every failure is an [`Error`] carrying the
//! exception type it would have been in .NET and the same message text.

use std::fmt;
use std::path::{Path, PathBuf};

/// The .NET exception type an [`Error`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `System.IO.InvalidDataException`
    InvalidData,
    /// `System.IO.IOException` (the base type itself)
    Io,
    /// `System.IO.EndOfStreamException` (an `IOException`)
    EndOfStream,
    /// `System.IO.FileNotFoundException` (an `IOException`)
    FileNotFound,
    /// `System.IO.DirectoryNotFoundException` (an `IOException`)
    DirectoryNotFound,
    /// `System.UnauthorizedAccessException`
    UnauthorizedAccess,
    /// `System.ArgumentException`
    Argument,
    /// `System.ArgumentOutOfRangeException` (an `ArgumentException`)
    ArgumentOutOfRange,
    /// `System.Security.Cryptography.CryptographicException`
    Cryptographic,
    /// `System.NotSupportedException`
    NotSupported,
    /// `System.OverflowException` (checked arithmetic, negative array sizes)
    Overflow,
    /// `System.IndexOutOfRangeException`
    IndexOutOfRange,
    /// `System.OperationCanceledException` (the system aborted the I/O request)
    OperationCanceled,
}

/// A failure with the exception type and message the C# helper would have had.
#[derive(Debug, Clone)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    /// `ProsperoErrorInfo`: the bytes are readable but use a layout this reader does not implement (as opposed to a
    /// wrong key or corruption). In C# the mark travels in `Exception.Data` and is looked up through the inner
    /// exceptions, so wrapping an error keeps it (see [`Error::wrap_invalid_data`]).
    pub unsupported: bool,
}

pub type PResult<T> = Result<T, Error>;

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), unsupported: false }
    }

    pub fn invalid_data(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidData, message)
    }

    /// `ProsperoErrorInfo.Unsupported`: an `InvalidDataException` marked as an unsupported format/layout.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self { kind: ErrorKind::InvalidData, message: message.into(), unsupported: true }
    }

    /// `new InvalidDataException(message, inner)`: the unsupported mark of the inner exception stays visible.
    pub fn wrap_invalid_data(message: impl Into<String>, inner: &Error) -> Self {
        Self { kind: ErrorKind::InvalidData, message: message.into(), unsupported: inner.unsupported }
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Io, message)
    }

    pub fn end_of_stream(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::EndOfStream, message)
    }

    /// `Stream.ReadExactly` running out of bytes.
    pub fn end_of_stream_default() -> Self {
        Self::new(ErrorKind::EndOfStream, "Unable to read beyond the end of the stream.")
    }

    pub fn file_not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::FileNotFound, message)
    }

    /// `new ArgumentException(message, paramName)`.
    pub fn argument(message: impl AsRef<str>, param: &str) -> Self {
        Self::new(ErrorKind::Argument, format!("{} (Parameter '{}')", message.as_ref(), param))
    }

    /// `new ArgumentException(message)`.
    pub fn argument_plain(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Argument, message)
    }

    /// What a span slice / `ThrowHelper.ThrowArgumentOutOfRangeException()` throws.
    pub fn argument_out_of_range() -> Self {
        Self::new(ErrorKind::ArgumentOutOfRange, "Specified argument was out of the range of valid values.")
    }

    /// `new ArgumentOutOfRangeException(paramName)`.
    pub fn argument_out_of_range_param(param: &str) -> Self {
        Self::new(
            ErrorKind::ArgumentOutOfRange,
            format!("Specified argument was out of the range of valid values. (Parameter '{param}')"),
        )
    }

    /// `new ArgumentOutOfRangeException(paramName, message)`.
    pub fn argument_out_of_range_message(param: &str, message: &str) -> Self {
        Self::new(ErrorKind::ArgumentOutOfRange, format!("{message} (Parameter '{param}')"))
    }

    /// A `List<T>` indexer out of range.
    pub fn list_index_out_of_range() -> Self {
        Self::new(
            ErrorKind::ArgumentOutOfRange,
            "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')",
        )
    }

    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotSupported, message)
    }

    pub fn overflow() -> Self {
        Self::new(ErrorKind::Overflow, "Arithmetic operation resulted in an overflow.")
    }

    pub fn index_out_of_range() -> Self {
        Self::new(ErrorKind::IndexOutOfRange, "Index was outside the bounds of the array.")
    }

    /// `ex is IOException` (with its subclasses).
    pub fn is_io(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Io | ErrorKind::EndOfStream | ErrorKind::FileNotFound | ErrorKind::DirectoryNotFound
        )
    }

    /// `ex is ArgumentException` (with `ArgumentOutOfRangeException`).
    pub fn is_argument(&self) -> bool {
        matches!(self.kind, ErrorKind::Argument | ErrorKind::ArgumentOutOfRange)
    }

    pub fn is_invalid_data(&self) -> bool {
        self.kind == ErrorKind::InvalidData
    }

    /// An operating-system failure on `path`, as the exception .NET raises for it.
    ///
    /// PORT-NOTE: on Windows this is .NET's own table ([`Error::from_win32`]), so type and text are .NET's. Elsewhere
    /// the type (which decides the helper's error code and what callers catch) is the .NET one and the text is .NET's
    /// for the common cases (missing file or folder, access denied, already exists, short read); for anything else
    /// it is the operating system's own message as Rust words it, which can differ from .NET's wording.
    pub fn from_io(err: std::io::Error, path: &Path) -> Self {
        use std::io::ErrorKind as K;
        let shown = path.display().to_string();
        if cfg!(windows) {
            if let Some(code) = err.raw_os_error() {
                return Self::from_win32(code, Some(&shown));
            }
        }
        match err.kind() {
            K::NotFound => {
                // .NET looks at whether the parent folder is there to tell a missing folder from a missing file.
                let directory_missing =
                    path.parent().is_some_and(|parent| !parent.as_os_str().is_empty() && !parent.exists());
                if directory_missing {
                    Self::new(ErrorKind::DirectoryNotFound, format!("Could not find a part of the path '{shown}'."))
                } else {
                    Self::new(ErrorKind::FileNotFound, format!("Could not find file '{shown}'."))
                }
            }
            K::PermissionDenied => {
                Self::new(ErrorKind::UnauthorizedAccess, format!("Access to the path '{shown}' is denied."))
            }
            K::AlreadyExists => Self::new(ErrorKind::Io, format!("The file '{shown}' already exists.")),
            K::UnexpectedEof => Self::end_of_stream_default(),
            // "<the system's message> : '<path>'"
            _ => Self::new(ErrorKind::Io, format!("{} : '{shown}'", system_message(&err))),
        }
    }

    /// `Win32Marshal.GetExceptionForWin32Error(errorCode, path)`: the exception .NET makes of a Windows error code.
    pub fn from_win32(code: i32, path: Option<&str>) -> Self {
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        const ERROR_PATH_NOT_FOUND: i32 = 3;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_FILE_EXISTS: i32 = 80;
        const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
        const ERROR_OPERATION_ABORTED: i32 = 995;
        let path = path.filter(|path| !path.is_empty());
        match (code, path) {
            (ERROR_FILE_NOT_FOUND, Some(path)) => {
                Self::new(ErrorKind::FileNotFound, format!("Could not find file '{path}'."))
            }
            (ERROR_FILE_NOT_FOUND, None) => Self::new(ErrorKind::FileNotFound, "Unable to find the specified file."),
            (ERROR_PATH_NOT_FOUND, Some(path)) => {
                Self::new(ErrorKind::DirectoryNotFound, format!("Could not find a part of the path '{path}'."))
            }
            (ERROR_PATH_NOT_FOUND, None) => {
                Self::new(ErrorKind::DirectoryNotFound, "Could not find a part of the path.")
            }
            (ERROR_ACCESS_DENIED, Some(path)) => {
                Self::new(ErrorKind::UnauthorizedAccess, format!("Access to the path '{path}' is denied."))
            }
            (ERROR_ACCESS_DENIED, None) => Self::new(ErrorKind::UnauthorizedAccess, "Access to the path is denied."),
            (ERROR_ALREADY_EXISTS, Some(path)) => Self::new(
                ErrorKind::Io,
                format!("Cannot create '{path}' because a file or directory with the same name already exists."),
            ),
            // `PathTooLongException` (an `IOException`)
            (ERROR_FILENAME_EXCED_RANGE, Some(path)) => Self::new(
                ErrorKind::Io,
                format!("The path '{path}' is too long, or a component of the specified path is too long."),
            ),
            (ERROR_FILENAME_EXCED_RANGE, None) => Self::new(
                ErrorKind::Io,
                "The specified file name or path is too long, or a component of the specified path is too long.",
            ),
            (ERROR_SHARING_VIOLATION, Some(path)) => Self::new(
                ErrorKind::Io,
                format!("The process cannot access the file '{path}' because it is being used by another process."),
            ),
            (ERROR_SHARING_VIOLATION, None) => Self::new(
                ErrorKind::Io,
                "The process cannot access the file because it is being used by another process.",
            ),
            (ERROR_FILE_EXISTS, Some(path)) => Self::new(ErrorKind::Io, format!("The file '{path}' already exists.")),
            (ERROR_OPERATION_ABORTED, _) => Self::new(ErrorKind::OperationCanceled, "The operation was canceled."),
            // "<the system's message> : '<path>'." (the message alone when there is no path)
            (_, path) => {
                let message = system_message(&std::io::Error::from_raw_os_error(code));
                match path {
                    Some(path) => Self::new(ErrorKind::Io, format!("{message} : '{path}'.")),
                    None => Self::new(ErrorKind::Io, message),
                }
            }
        }
    }
}

/// `ERROR_ALREADY_EXISTS`: what creating a folder answers when a file or a folder of that name is there.
const ERROR_ALREADY_EXISTS: i32 = 183;

/// The operating system's text for an error (`Marshal.GetPInvokeErrorMessage`): Rust appends " (os error N)" to it.
fn system_message(err: &std::io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(index) if text.ends_with(')') => text[..index].to_string(),
        _ => text,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

// ---- checked arithmetic (`checked(...)`) ----

/// `checked((int)value)`.
pub fn checked_i32(value: i64) -> PResult<i32> {
    i32::try_from(value).map_err(|_| Error::overflow())
}

/// `checked((long)value)` of a `ulong`.
pub fn checked_i64_from_u64(value: u64) -> PResult<i64> {
    i64::try_from(value).map_err(|_| Error::overflow())
}

/// `checked(a + b)`.
pub fn checked_add(a: i64, b: i64) -> PResult<i64> {
    a.checked_add(b).ok_or_else(Error::overflow)
}

/// `checked(a - b)`.
pub fn checked_sub(a: i64, b: i64) -> PResult<i64> {
    a.checked_sub(b).ok_or_else(Error::overflow)
}

/// `checked(a * b)`.
pub fn checked_mul(a: i64, b: i64) -> PResult<i64> {
    a.checked_mul(b).ok_or_else(Error::overflow)
}

/// `new T[length]`: a negative length is an `OverflowException`.
pub fn array_len(length: i64) -> PResult<usize> {
    usize::try_from(length).map_err(|_| Error::overflow())
}

// ---- spans ----

/// `span.Slice(start, length)`: out of range is an `ArgumentOutOfRangeException`.
pub fn slice(data: &[u8], start: i64, length: i64) -> PResult<&[u8]> {
    if start < 0 || length < 0 || start as u64 > data.len() as u64 || length as u64 > data.len() as u64 - start as u64 {
        return Err(Error::argument_out_of_range());
    }
    Ok(&data[start as usize..start as usize + length as usize])
}

pub fn read_u16_le(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

pub fn read_u16_be(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([data[offset], data[offset + 1]])
}

pub fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
}

pub fn read_i32_le(data: &[u8], offset: usize) -> i32 {
    read_u32_le(data, offset) as i32
}

pub fn read_u32_be(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
}

pub fn read_u64_le(data: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[offset..offset + 8]);
    u64::from_le_bytes(bytes)
}

pub fn read_i64_le(data: &[u8], offset: usize) -> i64 {
    read_u64_le(data, offset) as i64
}

pub fn read_u64_be(data: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[offset..offset + 8]);
    u64::from_be_bytes(bytes)
}

// ---- strings ----

/// `Encoding.ASCII.GetString`: a byte outside ASCII decodes to `?`.
pub fn ascii_get_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| if b < 0x80 { b as char } else { '?' }).collect()
}

/// `Encoding.ASCII.GetBytes`: a character outside ASCII encodes to `?`.
pub fn ascii_get_bytes(text: &str) -> Vec<u8> {
    text.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect()
}

/// `Encoding.UTF8.GetString`: invalid sequences decode to U+FFFD.
pub fn utf8_get_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `string.IsNullOrWhiteSpace`.
pub fn is_null_or_white_space(text: Option<&str>) -> bool {
    text.is_none_or(|value| value.chars().all(char::is_whitespace))
}

/// The key two strings share when they are equal under `StringComparison.OrdinalIgnoreCase` (.NET compares the
/// upper-cased UTF-16 text). Also the sort key of `StringComparer.OrdinalIgnoreCase`.
pub fn ordinal_ignore_case_key(text: &str) -> Vec<u16> {
    let mut key = Vec::with_capacity(text.len());
    let mut buffer = [0u16; 2];
    for c in text.chars() {
        let upper = if c.is_ascii() {
            c.to_ascii_uppercase()
        } else if c == '\u{131}' {
            // .NET's invariant casing leaves the dotless i alone.
            c
        } else {
            // .NET's invariant upper-casing maps one character to one character; a character whose upper case is
            // several characters stays as it is.
            let mut mapped = c.to_uppercase();
            match (mapped.next(), mapped.next()) {
                (Some(single), None) => single,
                _ => c,
            }
        };
        key.extend_from_slice(upper.encode_utf16(&mut buffer));
    }
    key
}

/// `string.Equals(a, b, StringComparison.OrdinalIgnoreCase)`.
pub fn equals_ordinal_ignore_case(a: &str, b: &str) -> bool {
    ordinal_ignore_case_key(a) == ordinal_ignore_case_key(b)
}

/// `string.Length`: UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

// ---- paths ----

/// `Path.GetFullPath`: absolute and lexically normalized (`.`/`..` resolved, no file-system access).
pub fn get_full_path(path: &str) -> PResult<String> {
    // `PathInternal.IsEffectivelyEmpty`: on Windows a path of nothing but spaces is empty too.
    if path.is_empty() || (cfg!(windows) && path.chars().all(|c| c == ' ')) {
        return Err(Error::argument("The path is empty.", "path"));
    }
    if path.contains('\0') {
        return Err(Error::argument("Null character in path.", "path"));
    }
    let absolute = if cfg!(windows) {
        // GetFullPathNameW, which is what .NET calls too: resolves `.` and `..`, turns `/` into `\`.
        std::path::absolute(path).map_err(|err| Error::from_io(err, Path::new(path)))?
    } else {
        // std::path::absolute keeps `..` on Unix; .NET resolves it lexically.
        let joined = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            std::env::current_dir().map_err(|err| Error::from_io(err, Path::new(path)))?.join(path)
        };
        let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
        for component in joined.components() {
            match component {
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                std::path::Component::Normal(part) => parts.push(part),
                _ => {}
            }
        }
        let mut normalized = PathBuf::from("/");
        for part in parts {
            normalized.push(part);
        }
        normalized
    };
    Ok(absolute.to_string_lossy().into_owned())
}

/// `File.Exists`: a file is there (a folder does not count; any failure is `false`).
pub fn file_exists(path: &str) -> bool {
    // A path that ends with a separator names a folder: .NET answers `false` without looking.
    if path.ends_with('/') || (cfg!(windows) && path.ends_with('\\')) {
        return false;
    }
    Path::new(path).is_file()
}

/// `Directory.Exists`.
pub fn directory_exists(path: &str) -> bool {
    Path::new(path).is_dir()
}

/// `PathInternal.IsDirectorySeparator` on Windows.
fn is_windows_separator(unit: u8) -> bool {
    unit == b'\\' || unit == b'/'
}

/// `PathInternal.GetRootLength` on Windows: how much of a path is its root (`C:\`, `\\server\share`, `\\?\C:\`,
/// `\\.\device`). Counted in bytes of the UTF-8 text: the root always ends at an ASCII character.
fn windows_root_length(path: &str) -> usize {
    let path = path.as_bytes();
    let length = path.len();
    // `\\?\` and `\??\`, or `\\.\` and `\\?\` written with either separator.
    let extended =
        length >= 4 && path[0] == b'\\' && (path[1] == b'\\' || path[1] == b'?') && path[2] == b'?' && path[3] == b'\\';
    let device_syntax = extended
        || (length >= 4
            && is_windows_separator(path[0])
            && is_windows_separator(path[1])
            && (path[2] == b'.' || path[2] == b'?')
            && is_windows_separator(path[3]));
    // `\\?\UNC\`
    let device_unc =
        device_syntax && length >= 8 && path[4] == b'U' && path[5] == b'N' && path[6] == b'C' && is_windows_separator(path[7]);

    let mut index = 0;
    if (!device_syntax || device_unc) && length > 0 && is_windows_separator(path[0]) {
        if device_unc || (length > 1 && is_windows_separator(path[1])) {
            // UNC (`\\?\UNC\` or `\\`): past the prefix, then past server and share (two separators at most).
            index = if device_unc { 8 } else { 2 };
            let mut separators = 2;
            while index < length {
                if is_windows_separator(path[index]) {
                    separators -= 1;
                    if separators == 0 {
                        break;
                    }
                }
                index += 1;
            }
        } else {
            // Rooted on the current drive (`\folder`).
            index = 1;
        }
    } else if device_syntax {
        // A device path: everything up to the next separator, and that separator when something came before it
        // (`\\?\C:\`, not `\\?\\`).
        index = 4;
        while index < length && !is_windows_separator(path[index]) {
            index += 1;
        }
        if index < length && index > 4 && is_windows_separator(path[index]) {
            index += 1;
        }
    } else if length >= 2 && path[1] == b':' && path[0].is_ascii_alphabetic() {
        // A drive (`C:`), with the separator after it when there is one (`C:\`).
        index = 2;
        if length > 2 && is_windows_separator(path[2]) {
            index += 1;
        }
    }
    index
}

/// `Path.GetPathRoot` of a full path.
fn path_root(full_path: &str) -> &str {
    if cfg!(windows) {
        &full_path[..windows_root_length(full_path)]
    } else if full_path.starts_with('/') {
        "/"
    } else {
        ""
    }
}

/// `Directory.CreateDirectory`: makes the folder and every missing folder above it; a folder that is already there
/// is not an error.
pub fn create_directory(path: &str) -> PResult<()> {
    let full_path = get_full_path(path)?;
    if cfg!(windows) {
        create_directory_windows(&full_path)
    } else {
        std::fs::create_dir_all(&full_path).map_err(|err| Error::from_io(err, Path::new(&full_path)))
    }
}

/// .NET's `FileSystem.CreateDirectory` for Windows: which folders it tries to make, and which failure it reports
/// (the first one that is not "already there", with the path it happened on when a file is in the way).
fn create_directory_windows(full_path: &str) -> PResult<()> {
    if directory_exists(full_path) {
        return Ok(());
    }
    let bytes = full_path.as_bytes();
    // Without the trailing separator, or the same folder would be made twice.
    let mut length = bytes.len();
    if length >= 2 && is_windows_separator(bytes[length - 1]) {
        length -= 1;
    }
    let root_length = windows_root_length(full_path);

    // The folders that are not there yet, the deepest first. Every cut is at a separator, so inside the text.
    let mut missing: Vec<&str> = Vec::new();
    let mut some_path_exists = false;
    if length > root_length {
        let mut index = length as isize - 1;
        while index >= root_length as isize && !some_path_exists {
            let directory = &full_path[..index as usize + 1];
            if directory_exists(directory) {
                some_path_exists = true;
            } else {
                missing.push(directory);
            }
            while index > root_length as isize && !is_windows_separator(bytes[index as usize]) {
                index -= 1;
            }
            index -= 1;
        }
    }

    let count = missing.len();
    let mut created = true;
    let mut first_error = 0;
    let mut error_path = full_path;
    while let Some(name) = missing.pop() {
        match std::fs::create_dir(name) {
            Ok(()) => created = true,
            Err(err) => {
                created = false;
                if first_error == 0 {
                    let current = err.raw_os_error().unwrap_or(0);
                    if current != ERROR_ALREADY_EXISTS {
                        first_error = current;
                    } else if file_exists(name) {
                        // A file is in this folder's place.
                        first_error = current;
                        error_path = name;
                    } else if let Err(denied) = std::fs::metadata(name) {
                        // The folder cannot be looked at: that is the failure to report.
                        if denied.raw_os_error() == Some(5) {
                            first_error = 5;
                            error_path = name;
                        }
                    }
                    // Otherwise the folder appeared in the meantime (another process made it): not a failure.
                }
            }
        }
    }

    // `CreateDirectory("X:\")` when there is no drive X (and the same for a share or a device).
    if count == 0 && !some_path_exists {
        let root = path_root(full_path);
        if !directory_exists(root) {
            return Err(Error::from_win32(3, Some(root)));
        }
        return Ok(());
    }

    // Only a failure to make the folder that was asked for counts.
    if !created && first_error != 0 {
        return Err(Error::from_win32(first_error, Some(error_path)));
    }
    Ok(())
}

/// `Directory.Move(source, destination)`: renames a folder; nothing may be at the destination.
pub fn move_directory(source: &str, destination: &str) -> PResult<()> {
    let source_full = get_full_path(source)?;
    let destination_full = get_full_path(destination)?;
    let trim = |path: &str| -> String {
        let root = path_root(path).len();
        let ends_with_separator = path.ends_with('/') || (cfg!(windows) && path.ends_with('\\'));
        if path.len() > root && ends_with_separator {
            path[..path.len() - 1].to_string()
        } else {
            path.to_string()
        }
    };
    let (source_trimmed, destination_trimmed) = (trim(&source_full), trim(&destination_full));
    // The same path is refused, except to change the case of the name (where names ignore case).
    let same_path = if cfg!(windows) {
        equals_ordinal_ignore_case(&source_trimmed, &destination_trimmed)
    } else {
        source_trimmed == destination_trimmed
    };
    if same_path {
        let file_name = |path: &str| -> String {
            let start = path.rfind(|c| c == '/' || (cfg!(windows) && (c == '\\' || c == ':'))).map_or(0, |at| at + 1);
            path[start..].to_string()
        };
        if !cfg!(windows) || file_name(&source_trimmed) == file_name(&destination_trimmed) {
            return Err(Error::io("Source and destination path must be different."));
        }
    }

    if cfg!(windows) {
        if !equals_ordinal_ignore_case(path_root(&source_full), path_root(&destination_full)) {
            return Err(Error::io(
                "Source and destination path must have identical roots. Move will not work across volumes.",
            ));
        }
        // PORT-NOTE: .NET calls MoveFile, which refuses a destination that exists; Rust's rename may replace one,
        // so the destination is looked at first (a file or a folder, also a link that leads nowhere).
        if !same_path && std::fs::symlink_metadata(&destination_trimmed).is_ok() {
            return Err(Error::from_win32(ERROR_ALREADY_EXISTS, Some(&destination_full)));
        }
        return match std::fs::rename(&source_full, &destination_full) {
            Ok(()) => Ok(()),
            Err(err) => Err(match err.raw_os_error() {
                Some(2) => Error::from_win32(3, Some(&source_full)),
                Some(ERROR_ALREADY_EXISTS) => Error::from_win32(ERROR_ALREADY_EXISTS, Some(&destination_full)),
                // An `IOException` here, not an `UnauthorizedAccessException`.
                Some(5) => Error::io(format!("Access to the path '{source_full}' is denied.")),
                Some(code) => Error::from_win32(code, None),
                None => Error::io(system_message(&err)),
            }),
        };
    }

    // .NET on Unix: a destination that exists is refused, and so is a source that is not a folder.
    if !same_path && std::fs::symlink_metadata(&destination_trimmed).is_ok() {
        return Err(Error::io(format!(
            "Cannot create '{destination_full}' because a file or directory with the same name already exists."
        )));
    }
    if !directory_exists(&source_full) {
        return Err(Error::new(
            ErrorKind::DirectoryNotFound,
            format!("Could not find a part of the path '{source_full}'."),
        ));
    }
    std::fs::rename(&source_full, &destination_full).map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => Error::io(format!("Access to the path '{source_full}' is denied.")),
        _ => Error::from_io(err, Path::new(&source_full)),
    })
}

/// `Path.DirectorySeparatorChar`.
pub const DIRECTORY_SEPARATOR: char = std::path::MAIN_SEPARATOR;

/// `Path.IsPathRooted`.
pub fn is_path_rooted(path: &str) -> bool {
    let mut chars = path.chars();
    match chars.next() {
        None => false,
        Some('/') => true,
        Some(first) if cfg!(windows) => first == '\\' || (first.is_ascii_alphabetic() && chars.next() == Some(':')),
        Some(_) => false,
    }
}

// ---- files ----

/// A read-only file with .NET `FileStream` failure semantics.
pub struct PackageFile {
    file: std::fs::File,
    path: PathBuf,
    length: i64,
    /// `Stream.Position`, for the callers that read it as a stream.
    position: i64,
}

impl PackageFile {
    /// `new FileStream(path, FileMode.Open, FileAccess.Read, ...)` / `File.OpenRead`.
    pub fn open(path: &str) -> PResult<Self> {
        let path_buf = PathBuf::from(path);
        let file = std::fs::File::open(&path_buf).map_err(|err| Error::from_io(err, &path_buf))?;
        let metadata = file.metadata().map_err(|err| Error::from_io(err, &path_buf))?;
        if metadata.is_dir() {
            // .NET refuses to open a folder as a file.
            return Err(Error::new(
                ErrorKind::UnauthorizedAccess,
                format!("Access to the path '{}' is denied.", path_buf.display()),
            ));
        }
        let length = i64::try_from(metadata.len()).map_err(|_| Error::overflow())?;
        Ok(Self { file, path: path_buf, length, position: 0 })
    }

    /// `Stream.Length`.
    pub fn len(&self) -> i64 {
        self.length
    }

    /// `stream.Position = offset; stream.Read(buffer)`: bytes read, 0 at the end of the file.
    pub fn read_at(&mut self, offset: i64, buffer: &mut [u8]) -> PResult<usize> {
        use std::io::{Read, Seek, SeekFrom};
        if offset < 0 {
            return Err(Error::argument_out_of_range_message("value", "Non-negative number required."));
        }
        self.file.seek(SeekFrom::Start(offset as u64)).map_err(|err| Error::from_io(err, &self.path))?;
        let mut total = 0;
        while total < buffer.len() {
            match self.file.read(&mut buffer[total..]) {
                Ok(0) => break,
                Ok(read) => total += read,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(Error::from_io(err, &self.path)),
            }
        }
        Ok(total)
    }

    /// `stream.Position = offset; stream.ReadExactly(buffer)`.
    pub fn read_exactly_at(&mut self, offset: i64, buffer: &mut [u8]) -> PResult<()> {
        if self.read_at(offset, buffer)? < buffer.len() {
            return Err(Error::end_of_stream_default());
        }
        Ok(())
    }
}

/// `new FileInfo(path).Length`.
pub fn file_length(path: &str) -> PResult<i64> {
    let metadata = std::fs::metadata(path).map_err(|err| Error::from_io(err, Path::new(path)))?;
    if metadata.is_dir() {
        return Err(Error::file_not_found(format!("Could not find file '{path}'.")));
    }
    i64::try_from(metadata.len()).map_err(|_| Error::overflow())
}

// ---- streams ----

/// The part of `System.IO.Stream` the readers use: a length, a position that can be set, and a read that may return
/// fewer bytes than asked (0 at the end).
pub trait ReadStream {
    /// `Stream.Length`.
    fn length(&self) -> i64;
    /// `Stream.Position = value`.
    fn set_position(&mut self, position: i64) -> PResult<()>;
    /// `Stream.Read(buffer)`.
    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize>;

    /// `Stream.ReadExactly(buffer)`.
    fn read_exactly(&mut self, buffer: &mut [u8]) -> PResult<()> {
        let mut total = 0;
        while total < buffer.len() {
            let read = self.read(&mut buffer[total..])?;
            if read == 0 {
                return Err(Error::end_of_stream_default());
            }
            total += read;
        }
        Ok(())
    }
}

/// `new MemoryStream(bytes, writable: false)`.
pub struct MemoryStream<'a> {
    data: std::borrow::Cow<'a, [u8]>,
    position: i64,
}

impl<'a> MemoryStream<'a> {
    pub fn borrowed(data: &'a [u8]) -> Self {
        Self { data: std::borrow::Cow::Borrowed(data), position: 0 }
    }

    pub fn owned(data: Vec<u8>) -> MemoryStream<'static> {
        MemoryStream { data: std::borrow::Cow::Owned(data), position: 0 }
    }
}

impl ReadStream for MemoryStream<'_> {
    fn length(&self) -> i64 {
        self.data.len() as i64
    }

    fn set_position(&mut self, position: i64) -> PResult<()> {
        if position < 0 {
            return Err(Error::argument_out_of_range_message("value", "Non-negative number required."));
        }
        if position > i64::from(i32::MAX) {
            return Err(Error::argument_out_of_range_message(
                "value",
                "Stream length must be non-negative and less than 2^31 - 1 - origin.",
            ));
        }
        self.position = position;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize> {
        let remaining = self.data.len() as i64 - self.position;
        if remaining <= 0 {
            return Ok(0);
        }
        let take = buffer.len().min(remaining as usize);
        let start = self.position as usize;
        buffer[..take].copy_from_slice(&self.data[start..start + take]);
        self.position += take as i64;
        Ok(take)
    }
}

impl ReadStream for PackageFile {
    fn length(&self) -> i64 {
        self.len()
    }

    fn set_position(&mut self, position: i64) -> PResult<()> {
        if position < 0 {
            return Err(Error::argument_out_of_range_message("value", "Non-negative number required."));
        }
        self.position = position;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize> {
        let read = self.read_at(self.position, buffer)?;
        self.position += read as i64;
        Ok(read)
    }
}

/// `Array.Copy` inside one array (the ranges may overlap), with .NET's range failures.
pub fn array_copy_within(data: &mut [u8], source: i64, destination: i64, length: i64) -> PResult<()> {
    let total = data.len() as i64;
    if length < 0 {
        return Err(Error::argument_out_of_range_message("length", "Non-negative number required."));
    }
    if source < 0 || source > total || length > total - source {
        return Err(Error::argument(
            "Source array was not long enough. Check the source index, length, and the array's lower bounds.",
            "sourceArray",
        ));
    }
    if destination < 0 || destination > total || length > total - destination {
        return Err(Error::argument(
            "Destination array was not long enough. Check the destination index, length, and the array's lower bounds.",
            "destinationArray",
        ));
    }
    data.copy_within(source as usize..(source + length) as usize, destination as usize);
    Ok(())
}

/// `Array.Copy(source, sourceIndex, destination, destinationIndex, length)`, with .NET's range failures.
pub fn array_copy(source: &[u8], source_index: i64, destination: &mut [u8], destination_index: i64, length: i64) -> PResult<()> {
    if length < 0 {
        return Err(Error::argument_out_of_range_message("length", "Non-negative number required."));
    }
    if source_index < 0 || source_index > source.len() as i64 || length > source.len() as i64 - source_index {
        return Err(Error::argument(
            "Source array was not long enough. Check the source index, length, and the array's lower bounds.",
            "sourceArray",
        ));
    }
    if destination_index < 0
        || destination_index > destination.len() as i64
        || length > destination.len() as i64 - destination_index
    {
        return Err(Error::argument(
            "Destination array was not long enough. Check the destination index, length, and the array's lower bounds.",
            "destinationArray",
        ));
    }
    destination[destination_index as usize..(destination_index + length) as usize]
        .copy_from_slice(&source[source_index as usize..(source_index + length) as usize]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exception_families_follow_the_dotnet_hierarchy() {
        assert!(Error::file_not_found("x").is_io());
        assert!(Error::end_of_stream("x").is_io());
        assert!(Error::io("x").is_io());
        assert!(!Error::invalid_data("x").is_io());
        assert!(Error::argument_out_of_range().is_argument());
        assert!(Error::argument("m", "p").is_argument());
        assert!(!Error::overflow().is_argument());
        assert!(Error::unsupported("x").is_invalid_data());
        assert!(Error::unsupported("x").unsupported);
        assert!(!Error::invalid_data("x").unsupported);
        // The mark of an unsupported format stays visible through a wrapping exception.
        assert!(Error::wrap_invalid_data("outer", &Error::unsupported("inner")).unsupported);
        assert!(!Error::wrap_invalid_data("outer", &Error::io("inner")).unsupported);
        assert_eq!(Error::argument("The path is empty.", "path").message, "The path is empty. (Parameter 'path')");
    }

    #[test]
    fn checked_arithmetic_overflows_like_csharp_checked() {
        assert_eq!(checked_add(i64::MAX - 1, 1).unwrap(), i64::MAX);
        assert_eq!(checked_add(i64::MAX, 1).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_sub(i64::MIN, 1).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_mul(1 << 62, 2).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_i32(i64::from(i32::MAX)).unwrap(), i32::MAX);
        assert_eq!(checked_i32(i64::from(i32::MAX) + 1).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_i32(i64::from(i32::MIN) - 1).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_i64_from_u64(u64::MAX).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(checked_i64_from_u64(i64::MAX as u64).unwrap(), i64::MAX);
        assert_eq!(array_len(-1).unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(array_len(16).unwrap(), 16);
    }

    #[test]
    fn slices_and_copies_refuse_what_is_out_of_range() {
        let data = [1u8, 2, 3, 4];
        assert_eq!(slice(&data, 1, 2).unwrap(), &[2, 3]);
        assert_eq!(slice(&data, 4, 0).unwrap(), &[] as &[u8]);
        for (start, length) in [(-1, 1), (0, -1), (5, 0), (2, 3), (0, i64::MAX), (i64::MAX, 1)] {
            assert!(slice(&data, start, length).unwrap_err().is_argument(), "{start} {length}");
        }
        let mut destination = [0u8; 4];
        array_copy(&data, 1, &mut destination, 2, 2).unwrap();
        assert_eq!(destination, [0, 0, 2, 3]);
        assert!(array_copy(&data, 3, &mut destination, 0, 2).unwrap_err().message.starts_with("Source array"));
        assert!(array_copy(&data, 0, &mut destination, 3, 2).unwrap_err().message.starts_with("Destination array"));
        assert!(array_copy(&data, 0, &mut destination, 0, -1).is_err());
        let mut buffer = [1u8, 2, 3, 4, 5];
        array_copy_within(&mut buffer, 0, 2, 3).unwrap();
        assert_eq!(buffer, [1, 2, 1, 2, 3]);
        assert!(array_copy_within(&mut buffer, 3, 0, 3).is_err());
    }

    #[test]
    fn integers_are_read_in_both_byte_orders() {
        let data = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x88];
        assert_eq!(read_u16_le(&data, 0), 0x0201);
        assert_eq!(read_u16_be(&data, 0), 0x0102);
        assert_eq!(read_u32_le(&data, 4), 0x8807_0605);
        assert_eq!(read_i32_le(&data, 4), 0x8807_0605u32 as i32);
        assert_eq!(read_u32_be(&data, 0), 0x0102_0304);
        assert_eq!(read_u64_le(&data, 0), 0x8807_0605_0403_0201);
        assert_eq!(read_i64_le(&data, 0), 0x8807_0605_0403_0201u64 as i64);
        assert_eq!(read_u64_be(&data, 0), 0x0102_0304_0506_0788);
    }

    #[test]
    fn text_helpers_follow_dotnet() {
        // Encoding.ASCII: bytes over 0x7F decode to '?', characters over 0x7F encode to '?'.
        assert_eq!(ascii_get_string(&[b'a', 0x80, 0xFF, b'z']), "a??z");
        assert_eq!(ascii_get_bytes("aéz"), vec![b'a', b'?', b'z']);
        assert_eq!(utf8_get_string(&[b'o', b'k', 0xFF]), "ok\u{FFFD}");
        assert!(is_null_or_white_space(None));
        assert!(is_null_or_white_space(Some("")));
        assert!(is_null_or_white_space(Some(" \t\r\n\u{a0}\u{3000}")));
        assert!(!is_null_or_white_space(Some(" a ")));
        assert_eq!(utf16_len("aé\u{1F600}"), 4);
    }

    #[test]
    fn ordinal_ignore_case_compares_upper_cased_utf16() {
        assert!(equals_ordinal_ignore_case("Sce_Sys/Param.JSON", "sce_sys/param.json"));
        assert!(equals_ordinal_ignore_case("éa", "ÉA"));
        assert!(!equals_ordinal_ignore_case("a", "b"));
        // One character to one character only: the sharp s has no single upper case and stays itself.
        assert!(!equals_ordinal_ignore_case("ß", "SS"));
        // The dotless i is not an I.
        assert!(!equals_ordinal_ignore_case("\u{131}", "I"));
        // Sorting is by the upper-cased code units, so '_' (0x5F) comes after every letter.
        assert!(ordinal_ignore_case_key("a_") > ordinal_ignore_case_key("AZ"));
        assert!(ordinal_ignore_case_key("a") < ordinal_ignore_case_key("B"));
    }

    #[test]
    fn full_paths_are_absolute_and_normalized() {
        let here = std::env::current_dir().unwrap();
        let expected = here.join("a").join("c.pkg");
        assert_eq!(std::path::Path::new(&get_full_path("a/b/../c.pkg").unwrap()), expected.as_path());
        assert_eq!(std::path::Path::new(&get_full_path("./a/./c.pkg").unwrap()), expected.as_path());
        assert_eq!(get_full_path("").unwrap_err().message, "The path is empty. (Parameter 'path')");
        assert_eq!(get_full_path("a\0b").unwrap_err().message, "Null character in path. (Parameter 'path')");
        if cfg!(windows) {
            assert_eq!(get_full_path("   ").unwrap_err().message, "The path is empty. (Parameter 'path')");
            assert_eq!(get_full_path("C:/x/y/../z").unwrap(), "C:\\x\\z");
            // GetFullPathNameW drops the trailing dots and spaces of the last part.
            assert_eq!(get_full_path("C:\\x\\name. ").unwrap(), "C:\\x\\name");
        } else {
            assert_eq!(get_full_path("/x/y/../z").unwrap(), "/x/z");
            assert_eq!(get_full_path("/../..").unwrap(), "/");
        }
    }

    #[test]
    fn rooted_paths_are_recognized() {
        assert!(is_path_rooted("/a"));
        assert!(!is_path_rooted("a/b"));
        assert!(!is_path_rooted(""));
        assert_eq!(is_path_rooted("\\a"), cfg!(windows));
        assert_eq!(is_path_rooted("C:a"), cfg!(windows));
        assert_eq!(is_path_rooted("C:\\a"), cfg!(windows));
        assert!(!is_path_rooted("1:a"));
    }

    #[test]
    fn files_and_folders_are_told_apart() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().to_str().unwrap().to_string();
        let file = directory.path().join("a.bin");
        std::fs::write(&file, [1u8, 2, 3, 4, 5]).unwrap();
        let file = file.to_str().unwrap().to_string();

        assert!(file_exists(&file));
        assert!(!file_exists(&folder));
        assert!(!file_exists(&format!("{file}/")), "a path ending with a separator is never a file");
        assert!(!file_exists(&format!("{file}x")));
        assert!(directory_exists(&folder));
        assert!(!directory_exists(&file));
        assert_eq!(file_length(&file).unwrap(), 5);
        assert_eq!(file_length(&format!("{file}x")).unwrap_err().kind, ErrorKind::FileNotFound);
        assert_eq!(file_length(&folder).unwrap_err().kind, ErrorKind::FileNotFound);

        // Opening a folder or a missing file fails the way FileStream does.
        assert_eq!(PackageFile::open(&folder).err().unwrap().kind, ErrorKind::UnauthorizedAccess);
        let missing = PackageFile::open(&format!("{file}x")).err().unwrap();
        assert_eq!(missing.kind, ErrorKind::FileNotFound);
        assert_eq!(missing.message, format!("Could not find file '{file}x'."));

        let mut stream = PackageFile::open(&file).unwrap();
        assert_eq!(stream.len(), 5);
        let mut buffer = [0u8; 4];
        assert_eq!(stream.read_at(3, &mut buffer).unwrap(), 2);
        assert_eq!(&buffer[..2], &[4, 5]);
        assert_eq!(stream.read_at(9, &mut buffer).unwrap(), 0);
        assert!(stream.read_at(-1, &mut buffer).unwrap_err().is_argument());
        stream.read_exactly_at(1, &mut buffer).unwrap();
        assert_eq!(buffer, [2, 3, 4, 5]);
        assert_eq!(stream.read_exactly_at(2, &mut buffer).unwrap_err().kind, ErrorKind::EndOfStream);
    }

    #[test]
    fn windows_errors_become_the_dotnet_exceptions() {
        let missing = Error::from_win32(2, Some("C:\\a.pkg"));
        assert_eq!(missing.kind, ErrorKind::FileNotFound);
        assert_eq!(missing.message, "Could not find file 'C:\\a.pkg'.");
        assert_eq!(Error::from_win32(2, None).message, "Unable to find the specified file.");
        let folder = Error::from_win32(3, Some("Q:\\x"));
        assert_eq!(folder.kind, ErrorKind::DirectoryNotFound);
        assert_eq!(folder.message, "Could not find a part of the path 'Q:\\x'.");
        assert_eq!(Error::from_win32(3, Some("")).message, "Could not find a part of the path.");
        let denied = Error::from_win32(5, Some("C:\\x"));
        assert_eq!(denied.kind, ErrorKind::UnauthorizedAccess);
        assert!(!denied.is_io());
        assert_eq!(denied.message, "Access to the path 'C:\\x' is denied.");
        assert_eq!(Error::from_win32(5, None).message, "Access to the path is denied.");
        let exists = Error::from_win32(183, Some("C:\\x"));
        assert!(exists.is_io());
        assert_eq!(
            exists.message,
            "Cannot create 'C:\\x' because a file or directory with the same name already exists."
        );
        assert_eq!(Error::from_win32(80, Some("C:\\x")).message, "The file 'C:\\x' already exists.");
        assert_eq!(
            Error::from_win32(32, Some("C:\\x")).message,
            "The process cannot access the file 'C:\\x' because it is being used by another process."
        );
        assert_eq!(
            Error::from_win32(206, Some("C:\\x")).message,
            "The path 'C:\\x' is too long, or a component of the specified path is too long."
        );
        assert_eq!(Error::from_win32(995, Some("C:\\x")).kind, ErrorKind::OperationCanceled);
        // Anything else: the system's own text, then the path between quotes and a full stop.
        let other = Error::from_win32(123, Some("C:\\a<b"));
        assert!(other.is_io());
        assert!(other.message.ends_with(" : 'C:\\a<b'."), "{}", other.message);
        assert!(!other.message.contains("os error"), "{}", other.message);
        assert!(!Error::from_win32(123, None).message.contains('\''));
    }

    #[test]
    fn windows_roots_are_measured_like_dotnet() {
        for (path, root) in [
            ("C:\\a\\b", "C:\\"),
            ("C:/a", "C:/"),
            ("C:a", "C:"),
            ("C:", "C:"),
            ("\\a\\b", "\\"),
            ("a\\b", ""),
            ("", ""),
            ("\\\\server\\share\\a\\b", "\\\\server\\share"),
            ("\\\\server\\share", "\\\\server\\share"),
            ("\\\\server", "\\\\server"),
            ("\\\\?\\C:\\a", "\\\\?\\C:\\"),
            ("\\\\.\\C:\\a", "\\\\.\\C:\\"),
            ("\\\\.\\NUL.extracting.0123", "\\\\.\\NUL.extracting.0123"),
            ("\\\\?\\UNC\\server\\share\\a", "\\\\?\\UNC\\server\\share"),
            ("\\\\?\\", "\\\\?\\"),
            ("\\??\\C:\\a", "\\??\\C:\\"),
            ("1:\\a", ""),
        ] {
            assert_eq!(&path[..windows_root_length(path)], root, "{path}");
        }
    }

    #[test]
    fn create_directory_makes_the_missing_folders_and_reports_a_file_in_the_way() {
        let directory = tempfile::tempdir().unwrap();
        let deep = directory.path().join("a").join("b é").join("c");
        let deep_text = deep.to_str().unwrap().to_string();
        create_directory(&deep_text).unwrap();
        assert!(deep.is_dir());
        // A folder that is already there is not an error, with or without a separator at the end.
        create_directory(&deep_text).unwrap();
        create_directory(&format!("{deep_text}{DIRECTORY_SEPARATOR}")).unwrap();

        let file = directory.path().join("a").join("file.bin");
        std::fs::write(&file, [1u8]).unwrap();
        let file_text = file.to_str().unwrap().to_string();
        for below in [file_text.clone(), format!("{file_text}{DIRECTORY_SEPARATOR}x{DIRECTORY_SEPARATOR}y")] {
            let error = create_directory(&below).unwrap_err();
            assert!(error.is_io(), "{:?}", error.kind);
            if cfg!(windows) {
                // The path in the message is the file's, not the folder that was asked for.
                assert_eq!(
                    error.message,
                    format!("Cannot create '{file_text}' because a file or directory with the same name already exists.")
                );
            }
        }
        assert!(file.is_file());

        if cfg!(windows) {
            // No such drive letter, share or device: nothing to make the folder in.
            let error = create_directory("\\\\.\\NUL.extracting.0123").unwrap_err();
            assert_eq!(error.kind, ErrorKind::DirectoryNotFound);
            assert_eq!(error.message, "Could not find a part of the path '\\\\.\\NUL.extracting.0123'.");
        }
    }

    #[test]
    fn move_directory_renames_a_folder_and_never_replaces_anything() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
        let (source, destination) = (path("staging"), path("game"));
        std::fs::create_dir(&source).unwrap();
        std::fs::write(Path::new(&source).join("a.bin"), [1u8, 2]).unwrap();

        assert_eq!(move_directory(&source, &source).unwrap_err().message, "Source and destination path must be different.");

        // A folder (even an empty one) or a file at the destination is refused, and nothing moves.
        std::fs::create_dir(&destination).unwrap();
        let expected =
            format!("Cannot create '{destination}' because a file or directory with the same name already exists.");
        let error = move_directory(&source, &destination).unwrap_err();
        assert!(error.is_io());
        assert_eq!(error.message, expected);
        std::fs::remove_dir(&destination).unwrap();
        std::fs::write(&destination, [9u8]).unwrap();
        assert_eq!(move_directory(&source, &destination).unwrap_err().message, expected);
        assert_eq!(std::fs::read(&destination).unwrap(), [9u8]);
        std::fs::remove_file(&destination).unwrap();
        assert!(Path::new(&source).join("a.bin").is_file());

        move_directory(&source, &destination).unwrap();
        assert!(!Path::new(&source).exists());
        assert_eq!(std::fs::read(Path::new(&destination).join("a.bin")).unwrap(), [1u8, 2]);

        // The source is gone now.
        let error = move_directory(&source, &path("elsewhere")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::DirectoryNotFound);
        assert_eq!(error.message, format!("Could not find a part of the path '{source}'."));
    }

    #[test]
    fn a_memory_stream_reads_to_its_end_and_no_further() {
        let data = [1u8, 2, 3, 4, 5];
        let mut stream = MemoryStream::borrowed(&data);
        assert_eq!(stream.length(), 5);
        let mut buffer = [0u8; 3];
        assert_eq!(stream.read(&mut buffer).unwrap(), 3);
        assert_eq!(stream.read(&mut buffer).unwrap(), 2);
        assert_eq!(&buffer[..2], &[4, 5]);
        assert_eq!(stream.read(&mut buffer).unwrap(), 0);
        stream.set_position(4).unwrap();
        assert_eq!(stream.read_exactly(&mut buffer).unwrap_err().kind, ErrorKind::EndOfStream);
        stream.set_position(100).unwrap();
        assert_eq!(stream.read(&mut buffer).unwrap(), 0);
        assert!(stream.set_position(-1).is_err());

        let mut owned = MemoryStream::owned(vec![9, 8, 7]);
        owned.read_exactly(&mut buffer).unwrap();
        assert_eq!(buffer, [9, 8, 7]);
    }
}
