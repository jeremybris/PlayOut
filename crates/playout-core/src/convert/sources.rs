//! The files that make up one game image: what goes to the Recycle Bin once it is converted. A .cue and the files its
//! FILE lines name, a .gdi and its tracks, a .m3u and the discs it lists, the pieces of a split PS3 image, or a folder.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::util::fs::{path_exists, read_text_if_exists};
use crate::util::paths::lexical_normalize;

/// JavaScript's white space (`\s`, `trim()`): Unicode white space without U+0085, and the byte order mark. The patterns
/// below spell the same set `[\s\x{feff}&&[^\x{85}]]`.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `text.split(/\r?\n/)`.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// Node's `extname` of a file name: from its last dot, empty when it has none or only a leading one.
fn extname(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn dirname(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

async fn exists(path: &Path) -> bool {
    path_exists(path).await
}

fn resolve_in(dir: &Path, name: &str) -> PathBuf {
    let trimmed = js_trim(name);
    // `.replace(/^"(.*)"$/, '$1')`
    let clean = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    // Node's `isAbsolute` on Windows: a leading separator counts, with or without a drive.
    let named = Path::new(clean);
    if named.has_root() {
        PathBuf::from(clean)
    } else if matches!(named.components().next(), Some(Component::Prefix(_))) {
        // "C:x.bin": Node's `join` keeps it below `dir` (where no such file can be); `Path::join` would leave `dir`
        // for the current folder of that drive.
        let mut below = dir.as_os_str().to_os_string();
        below.push(std::path::MAIN_SEPARATOR_STR);
        below.push(clean);
        PathBuf::from(below)
    } else {
        lexical_normalize(dir.join(clean))
    }
}

static CUE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^[\s\x{feff}&&[^\x{85}]]*FILE[\s\x{feff}&&[^\x{85}]]+(?:"([^"]+)"|([^\s\x{feff}&&[^\x{85}]]+))"#)
        .expect("a valid pattern")
});

static GDI_TRACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^[\s\x{feff}&&[^\x{85}]]*(?:[0-9]+[\s\x{feff}&&[^\x{85}]]+){4}(?:"([^"]+)"|([^\s\x{feff}&&[^\x{85}]]+))"#,
    )
    .expect("a valid pattern")
});

fn named(captures: &regex::Captures<'_>) -> String {
    captures
        .get(1)
        .or_else(|| captures.get(2))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// The files a .cue sheet names (FILE "x.bin" BINARY).
pub fn cue_files(text: &str, dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in lines(text) {
        if let Some(m) = CUE_FILE.captures(line) {
            out.push(resolve_in(dir, &named(&m)));
        }
    }
    out
}

/// The track files a .gdi lists ("1 0 4 2352 track01.bin 0", the name possibly quoted).
pub fn gdi_files(text: &str, dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in lines(text).skip(1) {
        if let Some(m) = GDI_TRACK.captures(line) {
            out.push(resolve_in(dir, &named(&m)));
        }
    }
    out
}

/// The discs a .m3u playlist lists (comments and blank lines skipped).
pub fn m3u_files(text: &str, dir: &Path) -> Vec<PathBuf> {
    lines(text)
        .map(js_trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| resolve_in(dir, l))
        .collect()
}

static SPLIT_EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.([0-9]+|66600)$").expect("a valid pattern"));
static NUMBERED_666: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.666[0-9][0-9]$").expect("a valid pattern"));
static NUMBERED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.[0-9]+$").expect("a valid pattern"));

/// The image and every file it needs, as far as they exist (the image itself first).
pub async fn source_files(path: impl AsRef<Path>) -> anyhow::Result<Vec<PathBuf>> {
    let path = path.as_ref();
    let stat = tokio::fs::metadata(path).await?;
    if stat.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let dir = dirname(path);
    let base = file_name(path);
    let raw_ext = extname(&base).to_string();
    let ext = raw_ext.to_lowercase();
    let mut parts: Vec<PathBuf> = Vec::new();
    if ext == ".cue" || ext == ".gdi" || ext == ".m3u" {
        let text = read_text_if_exists(path).await.unwrap_or_default();
        parts = match ext.as_str() {
            ".cue" => cue_files(&text, &dir),
            ".gdi" => gdi_files(&text, &dir),
            _ => m3u_files(&text, &dir),
        };
        // A playlist's discs bring their own files (a .cue's BINs).
        if ext == ".m3u" {
            for disc in parts.clone() {
                if extname(&file_name(&disc)).to_lowercase() == ".cue" && exists(&disc).await {
                    let text = read_text_if_exists(&disc).await.unwrap_or_default();
                    parts.extend(cue_files(&text, &dirname(&disc)));
                }
            }
        }
    } else if SPLIT_EXT.is_match(&ext) {
        // A split PS3 image: "Game.iso.0, Game.iso.1, …" or "Game.66600, Game.66601, …".
        let stem = &base[..base.len() - raw_ext.len()];
        let numbered: &Regex = if ext == ".66600" {
            &NUMBERED_666
        } else {
            &NUMBERED
        };
        let prefix = format!("{stem}.");
        // `dirname` of a bare file name is the current folder.
        let listed = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir.as_path()
        };
        let mut entries = tokio::fs::read_dir(listed).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name != base && name.starts_with(&prefix) && numbered.is_match(&name[stem.len()..]) {
                // `join` normalizes, as for the files a sheet names.
                parts.push(lexical_normalize(dir.join(&name)));
            }
        }
    }
    let mut out = vec![path.to_path_buf()];
    for part in parts {
        if !out.iter().any(|o| o.as_os_str() == part.as_os_str()) && exists(&part).await {
            out.push(part);
        }
    }
    Ok(out)
}
