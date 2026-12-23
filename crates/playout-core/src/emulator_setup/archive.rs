//! Unpacking an emulator download into its folder: zip (PlayOut's own reader, Windows' tar.exe for zip64), 7z
//! (7zr.exe) and 7-Zip self-extracting .exe files; then the archive's single top-level folder is removed.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::anyhow;
use futures::future::BoxFuture;
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::types::{Runner, RunnerOptions};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{rename_retry, RenameRetryOptions};
use crate::util::real_fs::remove_tree;
use crate::util::text::js_trim;
use crate::util::zip::{extract_zip, ZipEntry, ZipOptions};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveKind {
    #[serde(rename = "zip")]
    Zip,
    #[serde(rename = "7z")]
    SevenZ,
    #[serde(rename = "sfx")]
    Sfx,
    #[serde(rename = "unknown")]
    Unknown,
}

impl ArchiveKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::SevenZ => "7z",
            ArchiveKind::Sfx => "sfx",
            ArchiveKind::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ArchiveKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ArchiveKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "zip" => Ok(ArchiveKind::Zip),
            "7z" => Ok(ArchiveKind::SevenZ),
            "sfx" => Ok(ArchiveKind::Sfx),
            "unknown" => Ok(ArchiveKind::Unknown),
            other => Err(anyhow!("unknown archive kind: {other}")),
        }
    }
}

/// 7-Zip and the SFX may take a while on a 500 MB archive behind an antivirus scan.
const EXTRACT_TIMEOUT_MS: u64 = 30 * 60_000;

/// How long clearing a folder may take: a file in it held open makes the removal retry for as long as it stays open.
const REMOVE_TIMEOUT_MS: u64 = 2 * 60_000;

/// `() => Promise<string>`: where 7zr.exe is (downloaded on first use by `sevenzip::ensure_seven_zip`).
pub type SevenZipFn = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync>;

/// What [`extract_archive`] needs.
#[derive(Clone)]
pub struct ExtractArchiveDeps {
    pub seven_zip: SevenZipFn,
    pub run: Runner,
    pub log: Logger,
    /// Bounds clearing a failed attempt's output (default 2 min).
    pub remove_timeout_ms: Option<u64>,
}

/// The options of [`extract_archive`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractArchiveOptions {
    /// How many single top-level folders are removed at most (default 2, see [`flatten_single_root`]).
    pub flatten_levels: Option<usize>,
}

/// The removal [`remove_bounded`] performs, replaced by a test (the seam the TypeScript test had by spying on
/// `realFs.rm`). Per thread: every test runs on its own thread, with its own current-thread runtime.
#[cfg(test)]
pub(super) type RemoveForTests =
    Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;

#[cfg(test)]
thread_local! {
    pub(super) static REMOVE_FOR_TESTS: std::cell::RefCell<Option<RemoveForTests>> =
        const { std::cell::RefCell::new(None) };
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Removes `path`, failing (the folder named) rather than hanging when a file in it is held open.
async fn remove_bounded(path: &Path, timeout_ms: Option<u64>) -> anyhow::Result<()> {
    let timeout_ms = timeout_ms.unwrap_or(REMOVE_TIMEOUT_MS);
    let folder = shown(path);
    let on_timeout = move || {
        anyhow!(t_main(
            "mainEmulatorSetup.archive.removeStuck",
            Some(&translate_vars! { "folder" => folder }),
        ))
    };
    #[cfg(test)]
    {
        let fake = REMOVE_FOR_TESTS.with(|cell| cell.borrow().clone());
        if let Some(fake) = fake {
            return crate::util::real_fs::remove_tree_with(
                path,
                timeout_ms,
                on_timeout,
                move |p| fake(p),
            )
            .await;
        }
    }
    remove_tree(path, timeout_ms, on_timeout).await
}

/// The archive's kind, from its first bytes (the file name's extension is not trusted).
pub async fn detect_archive(file: impl AsRef<Path>) -> anyhow::Result<ArchiveKind> {
    let mut handle = tokio::fs::File::open(file.as_ref()).await?;
    let mut head = [0u8; 6];
    let mut bytes_read = 0;
    while bytes_read < head.len() {
        let n = handle.read(&mut head[bytes_read..]).await?;
        if n == 0 {
            break;
        }
        bytes_read += n;
    }
    let b = &head[..bytes_read];
    if b.len() >= 4
        && b[0] == 0x50
        && b[1] == 0x4b
        && ((b[2] == 3 && b[3] == 4) || (b[2] == 5 && b[3] == 6))
    {
        return Ok(ArchiveKind::Zip);
    }
    if b.len() >= 6 && b == [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c] {
        return Ok(ArchiveKind::SevenZ);
    }
    if b.len() >= 2 && b[0] == 0x4d && b[1] == 0x5a {
        return Ok(ArchiveKind::Sfx);
    }
    Ok(ArchiveKind::Unknown)
}

/// The names in `dir`, and for each whether it is a real folder (not a link), as `readdir(withFileTypes)` tells.
async fn read_entries(dir: &Path) -> io::Result<Vec<(String, bool)>> {
    let mut out = Vec::new();
    let mut reader = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = reader.next_entry().await? {
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        out.push((entry.file_name().to_string_lossy().into_owned(), is_dir));
    }
    Ok(out)
}

/// While `dir` holds exactly one entry and it is a folder, move that folder's children up into `dir` (an archive's
/// "Dolphin-x64/" or "RetroArch-Win64/" level). A child named like the folder itself is handled. At most `levels`
/// levels (default 2; RetroArch's parts pass 1 so RetroArch_cores.7z keeps its "cores" folder).
pub async fn flatten_single_root(
    dir: impl AsRef<Path>,
    levels: Option<usize>,
) -> anyhow::Result<()> {
    let dir = dir.as_ref();
    let levels = levels.unwrap_or(2);
    for _level in 0..levels {
        let entries = read_entries(dir).await?;
        if entries.len() != 1 || !entries[0].1 {
            return Ok(());
        }
        let name = &entries[0].0;
        // Renamed aside first, so a child with the same name can move up into its place.
        let aside = dir.join(format!(
            "{name}.flatten-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_millis()
        ));
        rename_retry(dir.join(name), &aside, RenameRetryOptions::default()).await?;
        for (child, _) in read_entries(&aside).await? {
            rename_retry(
                aside.join(&child),
                dir.join(&child),
                RenameRetryOptions::default(),
            )
            .await?;
        }
        remove_bounded(&aside, None).await?;
    }
    Ok(())
}

/// Empties `dir` (a failed attempt's partial output) and recreates it.
async fn reset_dir(dir: &Path, timeout_ms: Option<u64>) -> anyhow::Result<()> {
    remove_bounded(dir, timeout_ms).await?;
    tokio::fs::create_dir_all(dir).await?;
    Ok(())
}

/// The last three lines of a tool's output, on one line.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = js_trim(text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

/// `result.stderr || result.stdout`.
fn output_of<'a>(stderr: &'a str, stdout: &'a str) -> &'a str {
    if stderr.is_empty() {
        stdout
    } else {
        stderr
    }
}

/// `String(code)` of an exit code (`null` for a program that did not start or timed out).
fn code_text(code: Option<i32>) -> String {
    match code {
        // Unsigned, as Node reads a Windows exit code.
        Some(code) => (code as u32).to_string(),
        None => "null".to_string(),
    }
}

/// Windows' bundled bsdtar (it reads zip64, which PlayOut's zip reader does not).
fn windows_tar() -> PathBuf {
    let root = std::env::var("SystemRoot")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("windir").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "C:\\Windows".to_string());
    Path::new(&root).join("System32").join("tar.exe")
}

async fn extract_zip_file(
    file: &Path,
    dest_dir: &Path,
    deps: &ExtractArchiveDeps,
) -> anyhow::Result<()> {
    // list_zip already turns backslash names (Azahar's msys2 zip) into '/', so "x\" folder entries are skipped as
    // folders; the map keeps the stored name and safe_entry_path rejects anything leaving dest_dir.
    let map = |entry: &ZipEntry| -> Option<String> {
        if entry.name.ends_with('\\') || entry.name.ends_with('/') {
            None
        } else {
            Some(entry.name.clone())
        }
    };
    match extract_zip(file, dest_dir, Some(&map), ZipOptions::default()).await {
        Ok(_) => return Ok(()),
        Err(err) => {
            deps.log.warn(format!(
                "{}: built-in unzip failed ({err}); using tar.exe",
                shown(file)
            ));
        }
    }
    reset_dir(dest_dir, deps.remove_timeout_ms).await?;
    let args = vec![
        "-xf".to_string(),
        shown(file),
        "-C".to_string(),
        shown(dest_dir),
    ];
    let result = (deps.run)(
        &shown(&windows_tar()),
        &args,
        Some(RunnerOptions {
            cwd: None,
            timeout_ms: Some(EXTRACT_TIMEOUT_MS),
        }),
    )
    .await?;
    if result.code != Some(0) {
        return Err(anyhow!(t_main(
            "mainEmulatorSetup.archive.tarFailed",
            Some(&translate_vars! {
                "file" => shown(file),
                "code" => code_text(result.code),
                "output" => tail(output_of(&result.stderr, &result.stdout)),
            }),
        )));
    }
    Ok(())
}

/// 7zr.exe x; exit 1 (warnings) is accepted and logged. Returns an error message, or None on success.
async fn seven_zip_extract(
    file: &Path,
    dest_dir: &Path,
    deps: &ExtractArchiveDeps,
) -> Option<String> {
    let attempt = async {
        let exe = (deps.seven_zip)().await?;
        let args = vec![
            "x".to_string(),
            "-y".to_string(),
            "-bd".to_string(),
            format!("-o{}", shown(dest_dir)),
            shown(file),
        ];
        let result = (deps.run)(
            &shown(&exe),
            &args,
            Some(RunnerOptions {
                cwd: None,
                timeout_ms: Some(EXTRACT_TIMEOUT_MS),
            }),
        )
        .await?;
        if result.code == Some(0) {
            return Ok(None);
        }
        if result.code == Some(1) {
            deps.log.warn(format!(
                "{}: 7-Zip finished with warnings: {}",
                shown(file),
                tail(output_of(&result.stderr, &result.stdout))
            ));
            return Ok(None);
        }
        anyhow::Ok(Some(format!(
            "7-Zip exit {}: {}",
            code_text(result.code),
            tail(output_of(&result.stderr, &result.stdout))
        )))
    };
    match attempt.await {
        Ok(failure) => failure,
        Err(err) => Some(err.to_string()),
    }
}

/// Unpack `file` (zip, 7z or 7-Zip SFX, recognised by content) into `dest_dir`, then remove a single top-level
/// folder. `dest_dir` should be a fresh staging folder: a failed attempt's output is cleared before a fallback runs.
/// `deps.remove_timeout_ms` bounds clearing that output (default 2 min: a file held open in it fails the unpack,
/// naming the folder, instead of holding it up). `options.flatten_levels` caps how many single top-level folders are
/// removed (default 2, see [`flatten_single_root`]).
pub async fn extract_archive(
    file: impl AsRef<Path>,
    dest_dir: impl AsRef<Path>,
    deps: &ExtractArchiveDeps,
    options: Option<ExtractArchiveOptions>,
) -> anyhow::Result<()> {
    let (file, dest_dir) = (file.as_ref(), dest_dir.as_ref());
    let options = options.unwrap_or_default();
    tokio::fs::create_dir_all(dest_dir).await?;
    let kind = detect_archive(file).await?;
    match kind {
        ArchiveKind::Zip => extract_zip_file(file, dest_dir, deps).await?,
        ArchiveKind::SevenZ => {
            if let Some(failure) = seven_zip_extract(file, dest_dir, deps).await {
                return Err(anyhow!(t_main(
                    "mainEmulatorSetup.archive.unpackFailed",
                    Some(&translate_vars! { "file" => shown(file), "error" => failure }),
                )));
            }
        }
        ArchiveKind::Sfx => {
            // A 7-Zip SFX is a 7z archive behind a small exe: 7zr reads it without running anything.
            if let Some(failure) = seven_zip_extract(file, dest_dir, deps).await {
                deps.log.warn(format!(
                    "{}: 7-Zip could not read the self-extractor ({failure}); running it",
                    shown(file)
                ));
                reset_dir(dest_dir, deps.remove_timeout_ms).await?;
                let args = vec![format!("-o{}", shown(dest_dir)), "-y".to_string()];
                let result = (deps.run)(
                    &shown(file),
                    &args,
                    Some(RunnerOptions {
                        cwd: None,
                        timeout_ms: Some(EXTRACT_TIMEOUT_MS),
                    }),
                )
                .await?;
                if result.code != Some(0) {
                    return Err(anyhow!(t_main(
                        "mainEmulatorSetup.archive.sfxFailed",
                        Some(&translate_vars! {
                            "file" => shown(file),
                            "code" => code_text(result.code),
                            "output" => tail(output_of(&result.stderr, &result.stdout)),
                        }),
                    )));
                }
            }
        }
        ArchiveKind::Unknown => {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.archive.notArchive",
                Some(&translate_vars! { "file" => shown(file) }),
            )));
        }
    }
    flatten_single_root(dest_dir, Some(options.flatten_levels.unwrap_or(2))).await
}
