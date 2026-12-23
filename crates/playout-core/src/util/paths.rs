//! Known folders and path text helpers (port of `src/main/util/paths.ts`).

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR};
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::host::host;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownFolders {
    pub user_profile: PathBuf,
    pub app_data: PathBuf,
    pub local_app_data: PathBuf,
    pub program_data: PathBuf,
    pub program_files: PathBuf,
    pub program_files_x86: PathBuf,
    pub public_dir: PathBuf,
    /// `C:` on Windows (no separator: build a path under it with `format!("{drive}\\...")`, since
    /// `Path::new("C:").join("x")` is the drive-relative `C:x`), `/` on Linux.
    pub system_drive: String,
}

/// `env.NAME || fallback`: an unset or empty variable is the fallback.
fn env_or(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Node's `os.homedir()`: on Windows `USERPROFILE` when it is set, else the profile folder the system names (which is
/// all `dirs` asks for).
pub(crate) fn home_dir() -> PathBuf {
    if cfg!(windows) {
        if let Some(profile) = env_or("USERPROFILE") {
            return PathBuf::from(profile);
        }
    }
    dirs::home_dir().unwrap_or_default()
}

/// Node's `join(systemDrive, ...parts)`: `C:` + `\ProgramData` (never the drive-relative `C:ProgramData`).
fn under_drive(drive: &str, parts: &[&str]) -> PathBuf {
    let mut out = drive.trim_end_matches(['\\', '/']).to_string();
    for part in parts {
        out.push(MAIN_SEPARATOR);
        out.push_str(part);
    }
    PathBuf::from(out)
}

pub fn known_folders() -> KnownFolders {
    if cfg!(target_os = "linux") {
        // The XDG folders stand in for their Windows counterparts, so code that keeps its own files under "local
        // app data" writes to ~/.local/share and nothing ever creates an AppData folder in the home directory.
        let home = env_or("HOME").map(PathBuf::from).unwrap_or_else(home_dir);
        return KnownFolders {
            app_data: env_or("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config")),
            local_app_data: env_or("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share")),
            program_data: PathBuf::from("/usr/share"),
            program_files: PathBuf::from("/opt"),
            program_files_x86: PathBuf::from("/opt"),
            public_dir: home.clone(),
            user_profile: home,
            system_drive: "/".to_string(),
        };
    }
    let user_profile = env_or("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(home_dir);
    let system_drive = env_or("SystemDrive").unwrap_or_else(|| "C:".to_string());
    KnownFolders {
        app_data: env_or("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Roaming")),
        local_app_data: env_or("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_profile.join("AppData").join("Local")),
        program_data: env_or("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| under_drive(&system_drive, &["ProgramData"])),
        program_files: env_or("ProgramW6432")
            .or_else(|| env_or("ProgramFiles"))
            .map(PathBuf::from)
            .unwrap_or_else(|| under_drive(&system_drive, &["Program Files"])),
        program_files_x86: env_or("ProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| under_drive(&system_drive, &["Program Files (x86)"])),
        public_dir: env_or("PUBLIC")
            .map(PathBuf::from)
            .unwrap_or_else(|| under_drive(&system_drive, &["Users", "Public"])),
        user_profile,
        system_drive,
    }
}

/// The executable to register for "launch at login": the portable stub exe when a portable build set
/// `PORTABLE_EXECUTABLE_FILE` (the extracted `%TEMP%\nsXXXX.tmp\app\PlayOut.exe` is deleted on exit), otherwise
/// the running executable. `get_login_item_settings` must be asked with the same path/args that were registered.
pub fn login_item_path() -> PathBuf {
    match std::env::var_os("PORTABLE_EXECUTABLE_FILE") {
        Some(path) => PathBuf::from(path),
        None => host().exe_path(),
    }
}

/// The file `cargo xtask dist --archive` puts into the portable .zip, below the program's folder.
pub const PORTABLE_MARKER: &str = "resources/portable.txt";

/// PORT-NOTE: electron-builder's portable stub set `PORTABLE_EXECUTABLE_*` for the program it unpacked. The Rust
/// version's portable package is a plain .zip with no stub, so a marker file in it says the same.
pub fn has_portable_marker(exe: &Path) -> bool {
    exe.parent()
        .is_some_and(|dir| dir.join(PORTABLE_MARKER).is_file())
}

static WINDOWS_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%([^%]+)%").expect("static regex"));

/// Expand %VAR% style Windows environment references and a leading ~.
pub fn expand_windows_vars(input: &str) -> String {
    let out = WINDOWS_VAR
        .replace_all(input, |caps: &Captures<'_>| {
            let name = &caps[1];
            // `std::env::var` panics on a name holding '=' or NUL: such a reference is left as written.
            if name.contains(['=', '\0']) {
                return caps[0].to_string();
            }
            std::env::var(name)
                .or_else(|_| std::env::var(name.to_uppercase()))
                .unwrap_or_else(|_| caps[0].to_string())
        })
        .into_owned();
    match out.strip_prefix('~') {
        // Node's join: the rest is appended (never taken as a new root) and the whole normalized.
        Some(rest) => {
            let mut joined = home_dir().into_os_string();
            joined.push(MAIN_SEPARATOR.to_string());
            joined.push(rest);
            let mut out = lexical_normalize(Path::new(&joined))
                .to_string_lossy()
                .into_owned();
            // A trailing separator stays, as Node's join keeps it.
            if rest.ends_with(std::path::is_separator) && !out.ends_with(MAIN_SEPARATOR) {
                out.push(MAIN_SEPARATOR);
            }
            out
        }
        None => out,
    }
}

/// Normalise a Windows path for comparisons: lower-case, backslashes, no trailing separator.
pub fn normalize_path(p: impl AsRef<Path>) -> String {
    p.as_ref()
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// True when `child` is inside `parent` (both absolute Windows paths).
pub fn is_inside(parent: impl AsRef<Path>, child: impl AsRef<Path>) -> bool {
    let a = normalize_path(parent) + "\\";
    let b = normalize_path(child) + "\\";
    b.starts_with(&a)
}

/// Node's `path.normalize`, without touching the disk: `.` and doubled separators dropped, `..` resolved against
/// the part before it (kept at the start of a relative path, dropped at a root), the platform's separator.
///
/// Put together as text: `PathBuf::push` would take a part in the middle that looks like a drive (`C:\X\D:\foo`) for
/// a new start and drop everything before it.
pub fn lexical_normalize(path: impl AsRef<Path>) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut rooted = false;
    let mut parts: Vec<&OsStr> = Vec::new();
    for component in path.as_ref().components() {
        match component {
            Component::Prefix(drive) => {
                let text = drive.as_os_str();
                prefix = Some(match text.to_str() {
                    // `//server/share`; in a verbatim prefix (`\\?\`) a '/' is part of a name.
                    Some(name) if name.contains('/') && !drive.kind().is_verbatim() => {
                        name.replace('/', "\\").into()
                    }
                    _ => text.to_os_string(),
                });
            }
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(OsStr::new("..")),
            },
            Component::Normal(name) => parts.push(name),
        }
    }
    if parts.is_empty() && !rooted {
        parts.push(OsStr::new("."));
    }
    let separator = MAIN_SEPARATOR.to_string();
    let mut out = OsString::new();
    match prefix {
        Some(prefix) => out.push(prefix),
        // `a\..\D:foo`: what is left of a relative path must not turn into a drive path (Node writes the '.\' too).
        None if cfg!(windows) && !rooted && starts_like_a_drive(parts[0]) => out.push(".\\"),
        None => {}
    }
    if rooted {
        out.push(&separator);
    }
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(&separator);
        }
        out.push(part);
    }
    PathBuf::from(out)
}

/// `D:` or `D:foo`.
fn starts_like_a_drive(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.len() >= 2 && name[0].is_ascii_alphabetic() && name[1] == b':'
}

/// Node's `path.resolve(path)`: absolute (against the current folder) and normalized, without touching the disk
/// (no symlink is followed, the path need not exist). `resolve("")` is the current folder.
///
/// PORT-NOTE: on Windows the dots and spaces a name ends with go too (`Documents.` is `Documents`), which Node's
/// resolve keeps. Rust's file calls hand such a path to Windows, which drops them as well: the checks made on a
/// resolved path (never write to the Documents folder itself, ...) must see the folder that will really be used.
pub fn resolve(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    // `std::path::absolute` refuses an empty path.
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    lexical_normalize(absolute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_compares_windows_paths() {
        assert_eq!(normalize_path("C:/Games/Foo/"), "c:\\games\\foo");
        assert!(is_inside("C:\\Games", "c:/games/Foo"));
        assert!(!is_inside("C:\\Games", "C:\\GamesExtra\\Foo"));
        assert!(is_inside("C:\\Games", "C:\\Games"));
    }

    #[test]
    fn expands_known_variables_and_keeps_unknown_ones() {
        assert_eq!(
            expand_windows_vars("%PLAYOUT_NO_SUCH_VARIABLE%\\x"),
            "%PLAYOUT_NO_SUCH_VARIABLE%\\x"
        );
        let home = home_dir();
        assert_eq!(
            PathBuf::from(expand_windows_vars("~/saves/../x")),
            lexical_normalize(home.join("x"))
        );
        // Compared as text: a trailing separator is kept.
        let kept = expand_windows_vars("~/saves/");
        assert!(kept.ends_with(&format!("{MAIN_SEPARATOR}saves{MAIN_SEPARATOR}")));
        assert!(!expand_windows_vars("~/saves").ends_with(MAIN_SEPARATOR));
    }

    #[test]
    fn lexical_normalize_resolves_dots_without_the_disk() {
        let sep = MAIN_SEPARATOR;
        assert_eq!(
            lexical_normalize("a/./b/../c").to_string_lossy(),
            format!("a{sep}c")
        );
        assert_eq!(
            lexical_normalize("../a").to_string_lossy(),
            format!("..{sep}a")
        );
        assert_eq!(lexical_normalize("a/..").to_string_lossy(), ".");
        assert!(resolve("x/../y").is_absolute());
        assert_eq!(resolve(""), resolve("."));
        assert!(resolve("").is_absolute());
        assert_eq!(resolve(""), std::env::current_dir().unwrap());
    }

    #[test]
    fn a_path_keeps_what_it_starts_with() {
        let sep = MAIN_SEPARATOR;
        let normal = |p: &str| lexical_normalize(p).to_string_lossy().into_owned();
        assert_eq!(normal("/a/../../b/"), format!("{sep}b"));
        assert_eq!(normal("a/../../.."), format!("..{sep}.."));
        assert_eq!(normal(""), ".");
        assert_eq!(resolve("/x/../y"), resolve("/y"));
    }

    // Every expectation here is what Node 24's path.win32 answers.
    #[cfg(windows)]
    #[test]
    fn a_drive_like_part_in_the_middle_is_no_new_start() {
        for (path, expected) in [
            (r"C:\X\D:\foo", r"C:\X\D:\foo"),
            (r"C:\X\D:foo", r"C:\X\D:foo"),
            (r"C:\X\..\D:\foo", r"C:\D:\foo"),
            (r"C:\X\D:\..\y", r"C:\X\y"),
            (r"a\..\D:foo", r".\D:foo"),
            (r".\D:\foo", r".\D:\foo"),
            ("D:foo", "D:foo"),
            ("D:", "D:."),
            (r"D:\", r"D:\"),
            (r"D:..\x", r"D:..\x"),
            (r"D:foo\..\..", "D:.."),
            (r"C:\..\a", r"C:\a"),
            (r"\a\..\..", r"\"),
            (r"\\srv\sh\a\..\..\b", r"\\srv\sh\b"),
            ("//srv/sh/a", r"\\srv\sh\a"),
        ] {
            assert_eq!(
                lexical_normalize(path).to_string_lossy(),
                expected,
                "{path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn resolve_answers_the_path_windows_will_use() {
        let text = |p: &str| resolve(p).to_string_lossy().into_owned();
        assert_eq!(text(r"C:\a\Documents. "), r"C:\a\Documents");
        assert_eq!(text(r"C:\x\D:\y"), r"C:\x\D:\y");
        let here = std::env::current_dir().unwrap();
        let drive = here.to_string_lossy()[..2].to_string();
        assert_eq!(resolve(format!("{drive}foo")), here.join("foo"));
        assert_eq!(text(r"\x"), format!(r"{drive}\x"));
    }

    #[test]
    fn known_folders_are_all_named() {
        let folders = known_folders();
        assert!(!folders.user_profile.as_os_str().is_empty());
        assert!(!folders.local_app_data.as_os_str().is_empty());
        assert!(!folders.system_drive.is_empty());
        assert_eq!(
            under_drive("C:", &["Users", "Public"]).to_string_lossy(),
            format!("C:{0}Users{0}Public", MAIN_SEPARATOR)
        );
    }

    #[test]
    fn a_copy_from_the_portable_zip_knows_it_is_portable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("PlayOut.exe");
        std::fs::create_dir(dir.path().join("resources")).unwrap();
        assert!(!has_portable_marker(&exe));
        std::fs::write(dir.path().join(PORTABLE_MARKER), "").unwrap();
        assert!(has_portable_marker(&exe));
    }
}
