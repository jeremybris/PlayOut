use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::translate_vars;

use super::ini::{set_ini_values, IniStyle, SetIniValuesOptions};
use super::types::{Runner, RunnerOptions};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::paths::lexical_normalize;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::zip::{extract_zip_entry, list_zip, ZipEntry, ZipOptions};

/// `emuDirOf(id)`: the emulator's folder, or None when it is not installed.
pub type EmuDirOf = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// What the BIOS sync needs: where each installed emulator lives and the data Emulation folder.
#[derive(Clone)]
pub struct BiosContext {
    /// The emulator's folder (<root>\<folder>), or None when it is not installed (its sync is skipped).
    pub emu_dir_of: EmuDirOf,
    /// The data Emulation folder D (its bios\ folder holds the user's files).
    pub data_dir: PathBuf,
    pub run: Runner,
    pub log: Logger,
}

/// `set_ini_values`, as the BIOS sync calls it (the seam the TypeScript test had by mocking './ini').
pub(crate) type SetIni = Arc<
    dyn Fn(
            PathBuf,
            String,
            IndexMap<String, String>,
            SetIniValuesOptions,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

fn real_set_ini() -> SetIni {
    Arc::new(
        |file: PathBuf,
         section: String,
         values: IndexMap<String, String>,
         options: SetIniValuesOptions| {
            async move { set_ini_values(&file, &section, &values, Some(options)).await }.boxed()
        },
    )
}

const RPCS3_INSTALL_TIMEOUT_MS: u64 = 10 * 60 * 1000;

const RM_FORCE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// One entry of a folder, as `readdir(withFileTypes)` tells it (links are neither files nor folders).
struct Entry {
    name: String,
    is_file: bool,
    is_directory: bool,
}

async fn read_dir_safe(dir: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    let Ok(mut reader) = tokio::fs::read_dir(dir).await else {
        return out;
    };
    while let Ok(Some(entry)) = reader.next_entry().await {
        let kind = entry.file_type().await.ok();
        out.push(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file: kind.is_some_and(|k| k.is_file()),
            is_directory: kind.is_some_and(|k| k.is_dir()),
        });
    }
    out
}

/// True when the two files have the same content.
async fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(sa), Ok(sb)) = (tokio::fs::metadata(a).await, tokio::fs::metadata(b).await) else {
        return false;
    };
    if sa.len() != sb.len() {
        return false;
    }
    let (Ok(ba), Ok(bb)) = (tokio::fs::read(a).await, tokio::fs::read(b).await) else {
        return false;
    };
    ba == bb
}

/// `/\.ext$/i` on a file name.
fn has_extension(name: &str, dot_ext: &str) -> bool {
    name.len() >= dot_ext.len()
        && name.is_char_boundary(name.len() - dot_ext.len())
        && name[name.len() - dot_ext.len()..].eq_ignore_ascii_case(dot_ext)
}

/// Link the user's BIOS files into the emulators that need them copied or installed (RPCS3 firmware, Ryujinx keys
/// and firmware, Dolphin IPL, mGBA BIOS keys). Idempotent; each emulator's sync is independent. Absent BIOS files
/// are normal and silent. Returns short user-facing notices for what failed.
pub async fn sync_bios(ctx: &BiosContext) -> Vec<String> {
    sync_bios_with(ctx, &real_set_ini()).await
}

#[derive(Clone, Copy)]
enum Step {
    Rpcs3,
    RyujinxKeys,
    RyujinxFirmware,
    DolphinIpl,
    Mgba,
}

/// [`sync_bios`] with the INI writer given.
pub(crate) async fn sync_bios_with(ctx: &BiosContext, set_ini: &SetIni) -> Vec<String> {
    // Node's `join` normalized every path built from these two (separators, dots), and mGBA's config is given such paths
    // as text.
    let ctx = &BiosContext {
        data_dir: lexical_normalize(&ctx.data_dir),
        ..ctx.clone()
    };
    let mut notices: Vec<String> = Vec::new();
    let steps: [(&str, &str, Step); 5] = [
        ("RPCS3", "RPCS3", Step::Rpcs3),
        ("RYUJINX", "Ryujinx", Step::RyujinxKeys),
        ("RYUJINX", "Ryujinx", Step::RyujinxFirmware),
        ("DOLPHIN", "Dolphin", Step::DolphinIpl),
        ("MGBA", "mGBA", Step::Mgba),
    ];
    for (id, name, step) in steps {
        let Some(emu_dir) = (ctx.emu_dir_of)(id) else {
            continue;
        };
        let emu_dir = lexical_normalize(emu_dir);
        let result = match step {
            Step::Rpcs3 => sync_rpcs3(&emu_dir, ctx).await,
            Step::RyujinxKeys => sync_ryujinx_keys(&emu_dir, ctx).await,
            Step::RyujinxFirmware => sync_ryujinx_firmware(&emu_dir, ctx).await,
            Step::DolphinIpl => sync_dolphin_ipl(&emu_dir, ctx).await,
            Step::Mgba => sync_mgba(&emu_dir, ctx, set_ini).await,
        };
        match result {
            Ok(Some(notice)) => notices.push(notice),
            Ok(None) => {}
            Err(err) => {
                ctx.log.warn(format!("BIOS sync for {name} failed: {err}"));
                notices.push(t_main(
                    "mainEmulatorSetup.bios.failed",
                    Some(&translate_vars! { "emulator" => name, "error" => err.to_string() }),
                ));
            }
        }
    }
    notices
}

/// Node's `path.relative(from, to)` for two absolute paths (names compare without case on Windows).
fn relative(from: &Path, to: &Path) -> String {
    let same = |a: &Component<'_>, b: &Component<'_>| -> bool {
        let (a, b) = (
            a.as_os_str().to_string_lossy(),
            b.as_os_str().to_string_lossy(),
        );
        if cfg!(windows) {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    };
    let is_root = |c: &Component<'_>| matches!(c, Component::Prefix(_) | Component::RootDir);
    let from_parts: Vec<Component<'_>> = from.components().collect();
    let to_parts: Vec<Component<'_>> = to.components().collect();
    let from_root: Vec<&Component<'_>> = from_parts.iter().filter(|c| is_root(*c)).collect();
    let to_root: Vec<&Component<'_>> = to_parts.iter().filter(|c| is_root(*c)).collect();
    // Another drive: there is no relative path, the target is given whole.
    if from_root.len() != to_root.len()
        || from_root.iter().zip(&to_root).any(|(a, b)| !same(*a, *b))
    {
        return s(to);
    }
    let from_names: Vec<&Component<'_>> = from_parts.iter().filter(|c| !is_root(*c)).collect();
    let to_names: Vec<&Component<'_>> = to_parts.iter().filter(|c| !is_root(*c)).collect();
    let mut common = 0;
    while common < from_names.len()
        && common < to_names.len()
        && same(from_names[common], to_names[common])
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for _ in common..from_names.len() {
        out.push("..");
    }
    for part in &to_names[common..] {
        out.push(part.as_os_str());
    }
    s(&out)
}

/// D-relative path for notices, e.g. bios\PS3UPDAT.PUP.
fn shown(ctx: &BiosContext, path: &Path) -> String {
    let rel = relative(&ctx.data_dir, path);
    if rel.is_empty() {
        s(path)
    } else {
        rel
    }
}

/// `text.slice(0, count)` (UTF-16 code units, as JS counts them).
fn js_slice_start(text: &str, count: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(count).collect();
    String::from_utf16_lossy(&units)
}

/// RPCS3: install PS3UPDAT.PUP when the firmware (dev_flash\vsh\module\vsh.self) is missing.
async fn sync_rpcs3(emu_dir: &Path, ctx: &BiosContext) -> anyhow::Result<Option<String>> {
    let bios = ctx.data_dir.join("bios");
    let mut pup: Option<PathBuf> = None;
    for candidate in [
        bios.join("PS3UPDAT.PUP"),
        bios.join("ps3").join("PS3UPDAT.PUP"),
    ] {
        if is_file(&candidate).await {
            pup = Some(candidate);
            break;
        }
    }
    let Some(pup) = pup else {
        return Ok(None);
    };
    let vsh = emu_dir
        .join("dev_flash")
        .join("vsh")
        .join("module")
        .join("vsh.self");
    if exists(&vsh).await {
        return Ok(None);
    }
    ctx.log
        .info(format!("installing the PS3 firmware from {}", s(&pup)));
    let args = vec!["--headless".to_string(), "--installfw".to_string(), s(&pup)];
    let result = (ctx.run)(
        &s(&emu_dir.join("rpcs3.exe")),
        &args,
        Some(RunnerOptions {
            cwd: Some(emu_dir.to_path_buf()),
            timeout_ms: Some(RPCS3_INSTALL_TIMEOUT_MS),
        }),
    )
    .await?;
    if exists(&vsh).await {
        return Ok(None);
    }
    ctx.log.warn(format!(
        "RPCS3 firmware install failed (code {}): {}",
        match result.code {
            // Unsigned, as Node reads a Windows exit code.
            Some(code) => (code as u32).to_string(),
            None => "null".to_string(),
        },
        js_slice_start(&result.stderr, 500)
    ));
    Ok(Some(t_main(
        "mainEmulatorSetup.bios.ps3Firmware",
        Some(&translate_vars! { "file" => shown(ctx, &pup) }),
    )))
}

const SWITCH_KEY_DIRS: [&[&str]; 6] = [
    &["ryujinx", "keys"],
    &["switch"],
    &["yuzu", "keys"],
    &["eden", "keys"],
    &["citron", "keys"],
    &[],
];

fn join_parts(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

/// Ryujinx: copy prod.keys and title.keys into portable\system when missing there or different.
async fn sync_ryujinx_keys(emu_dir: &Path, ctx: &BiosContext) -> anyhow::Result<Option<String>> {
    let bios = ctx.data_dir.join("bios");
    let mut source: Option<PathBuf> = None;
    for parts in SWITCH_KEY_DIRS {
        let dir = join_parts(&bios, parts);
        if is_file(&dir.join("prod.keys")).await {
            source = Some(dir);
            break;
        }
    }
    let Some(source) = source else {
        return Ok(None);
    };
    let system = emu_dir.join("portable").join("system");
    let copy = async {
        tokio::fs::create_dir_all(&system).await?;
        for name in ["prod.keys", "title.keys"] {
            let from = source.join(name);
            if !is_file(&from).await {
                continue;
            }
            let to = system.join(name);
            if same_content(&from, &to).await {
                continue;
            }
            tokio::fs::copy(&from, &to).await?;
            ctx.log.info(format!("copied {} to {}", s(&from), s(&to)));
        }
        anyhow::Ok(())
    };
    if let Err(err) = copy.await {
        ctx.log.warn(format!("Ryujinx keys copy failed: {err}"));
        return Ok(Some(t_main(
            "mainEmulatorSetup.bios.switchKeys",
            Some(&translate_vars! { "file" => shown(ctx, &source) }),
        )));
    }
    Ok(None)
}

const SWITCH_FIRMWARE_DIRS: [&[&str]; 5] = [
    &["ryujinx", "firmware"],
    &["switch", "firmware"],
    &["yuzu", "firmware"],
    &["eden", "firmware"],
    &["citron", "firmware"],
];

/// How one firmware file is written.
enum NcaWrite {
    /// A loose file (or an installed <id>.nca\00) is copied.
    Copy(PathBuf),
    /// An entry of a zip is extracted.
    Zip { zip: PathBuf, entry: ZipEntry },
}

/// One firmware file to install: its NCA id and how to write it.
struct NcaSource {
    id: String,
    how: NcaWrite,
}

impl NcaSource {
    async fn write(&self, target: &Path) -> anyhow::Result<()> {
        match &self.how {
            NcaWrite::Copy(from) => {
                tokio::fs::copy(from, target).await?;
                Ok(())
            }
            NcaWrite::Zip { zip, entry } => {
                extract_zip_entry(zip, entry, target, ZipOptions::default()).await
            }
        }
    }
}

/// The NCA id: the file name up to its first '.' (0100...nca, abcd.cnmt.nca).
fn nca_id(name: &str) -> String {
    match name.find('.') {
        None => name.to_string(),
        Some(dot) => name[..dot].to_string(),
    }
}

/// `path.basename` of a zip entry's name ('/'-separated; '\' also separates on Windows).
fn entry_basename(name: &str) -> &str {
    let trimmed = name.trim_end_matches(|c| c == '/' || (cfg!(windows) && c == '\\'));
    trimmed
        .rsplit(|c| c == '/' || (cfg!(windows) && c == '\\'))
        .next()
        .unwrap_or(trimmed)
}

/// The NCAs a firmware folder holds: loose *.nca files (or the installed layout <id>.nca\00), or else the first
/// .zip in it that holds *.nca entries. Empty when the folder has none.
async fn firmware_sources(dir: &Path, ctx: &BiosContext) -> Vec<NcaSource> {
    let entries = read_dir_safe(dir).await;
    let mut loose: Vec<NcaSource> = Vec::new();
    for entry in &entries {
        if !has_extension(&entry.name, ".nca") {
            continue;
        }
        let full = dir.join(&entry.name);
        if entry.is_file {
            loose.push(NcaSource {
                id: nca_id(&entry.name),
                how: NcaWrite::Copy(full),
            });
        } else if entry.is_directory && is_file(&full.join("00")).await {
            loose.push(NcaSource {
                id: nca_id(&entry.name),
                how: NcaWrite::Copy(full.join("00")),
            });
        }
    }
    if !loose.is_empty() {
        return loose;
    }
    for entry in &entries {
        if !entry.is_file || !has_extension(&entry.name, ".zip") {
            continue;
        }
        let zip = dir.join(&entry.name);
        let list = match list_zip(&zip).await {
            Ok(list) => list,
            Err(err) => {
                ctx.log.warn(format!("skipping {}: {err}", s(&zip)));
                continue;
            }
        };
        let ncas: Vec<ZipEntry> = list
            .into_iter()
            .filter(|e| !e.name.ends_with('/') && has_extension(&e.name, ".nca"))
            .collect();
        if !ncas.is_empty() {
            return ncas
                .into_iter()
                .map(|e| NcaSource {
                    id: nca_id(entry_basename(&e.name)),
                    how: NcaWrite::Zip {
                        zip: zip.clone(),
                        entry: e,
                    },
                })
                .collect();
        }
    }
    Vec::new()
}

/// Ryujinx: install the Switch firmware into portable\bis\system\Contents\registered (each NCA as <id>.nca\00) when
/// that folder is missing or empty. Staged in registered.playout-tmp and renamed into place; a non-empty registered
/// folder is never touched.
async fn sync_ryujinx_firmware(
    emu_dir: &Path,
    ctx: &BiosContext,
) -> anyhow::Result<Option<String>> {
    let contents = emu_dir
        .join("portable")
        .join("bis")
        .join("system")
        .join("Contents");
    let registered = contents.join("registered");
    if !read_dir_safe(&registered).await.is_empty() {
        return Ok(None);
    }
    let bios = ctx.data_dir.join("bios");
    let mut source_dir: Option<PathBuf> = None;
    let mut sources: Vec<NcaSource> = Vec::new();
    for parts in SWITCH_FIRMWARE_DIRS {
        let dir = join_parts(&bios, parts);
        sources = firmware_sources(&dir, ctx).await;
        if !sources.is_empty() {
            source_dir = Some(dir);
            break;
        }
    }
    let Some(source_dir) = source_dir else {
        return Ok(None);
    };
    let staging = contents.join("registered.playout-tmp");
    let install = async {
        rm(&staging, RM_FORCE).await?;
        tokio::fs::create_dir_all(&staging).await?;
        for source in &sources {
            let folder = staging.join(format!("{}.nca", source.id));
            tokio::fs::create_dir_all(&folder).await?;
            source.write(&folder.join("00")).await?;
        }
        // Re-check: never replace a registered folder that filled up meanwhile.
        if !read_dir_safe(&registered).await.is_empty() {
            rm(&staging, RM_FORCE).await?;
            return Ok(());
        }
        rm(&registered, RM_FORCE).await?;
        tokio::fs::rename(&staging, &registered).await?;
        ctx.log.info(format!(
            "installed {} firmware files from {}",
            sources.len(),
            s(&source_dir)
        ));
        anyhow::Ok(())
    };
    match install.await {
        Ok(()) => Ok(None),
        Err(err) => {
            ctx.log
                .warn(format!("Ryujinx firmware install failed: {err}"));
            let _ = rm(&staging, RM_FORCE).await;
            Ok(Some(t_main(
                "mainEmulatorSetup.bios.switchFirmware",
                Some(&translate_vars! { "folder" => shown(ctx, &source_dir) }),
            )))
        }
    }
}

const GC_REGIONS: [&str; 3] = ["USA", "EUR", "JAP"];

/// Dolphin: copy bios\GC\<region>\IPL.bin to User\GC\<region>\IPL.bin when missing there.
async fn sync_dolphin_ipl(emu_dir: &Path, ctx: &BiosContext) -> anyhow::Result<Option<String>> {
    let bios = ctx.data_dir.join("bios");
    let mut failed: Vec<&str> = Vec::new();
    for region in GC_REGIONS {
        let mut from: Option<PathBuf> = None;
        for gc in ["GC", "gc"] {
            let candidate = bios.join(gc).join(region).join("IPL.bin");
            if is_file(&candidate).await {
                from = Some(candidate);
                break;
            }
        }
        let Some(from) = from else {
            continue;
        };
        let region_dir = emu_dir.join("User").join("GC").join(region);
        let to = region_dir.join("IPL.bin");
        if exists(&to).await {
            continue;
        }
        let copy = async {
            tokio::fs::create_dir_all(&region_dir).await?;
            tokio::fs::copy(&from, &to).await?;
            anyhow::Ok(())
        };
        match copy.await {
            Ok(()) => ctx.log.info(format!("copied {} to {}", s(&from), s(&to))),
            Err(err) => {
                ctx.log.warn(format!("Dolphin IPL copy failed: {err}"));
                failed.push(region);
            }
        }
    }
    Ok(if failed.is_empty() {
        None
    } else {
        Some(t_main(
            "mainEmulatorSetup.bios.gamecubeIpl",
            Some(&translate_vars! { "regions" => failed.join(", ") }),
        ))
    })
}

const MGBA_BIOS: [(&str, &str); 4] = [
    ("gba.bios", "gba_bios.bin"),
    ("gb.bios", "gb_bios.bin"),
    ("gbc.bios", "gbc_bios.bin"),
    ("sgb.bios", "sgb_bios.bin"),
];

/// mGBA: point [ports.qt] gba.bios/gb.bios/gbc.bios/sgb.bios at the BIOS files that exist in D\bios.
async fn sync_mgba(
    emu_dir: &Path,
    ctx: &BiosContext,
    set_ini: &SetIni,
) -> anyhow::Result<Option<String>> {
    let bios = ctx.data_dir.join("bios");
    let mut values: IndexMap<String, String> = IndexMap::new();
    for (key, file) in MGBA_BIOS {
        if is_file(&bios.join(file)).await {
            values.insert(key.to_string(), s(&bios.join(file)));
        }
    }
    if values.is_empty() {
        return Ok(None);
    }
    let written = set_ini(
        emu_dir.join("config.ini"),
        "ports.qt".to_string(),
        values,
        SetIniValuesOptions {
            style: Some(IniStyle::Tight),
            encoding: None,
        },
    )
    .await;
    if let Err(err) = written {
        ctx.log.warn(format!("mGBA BIOS keys failed: {err}"));
        return Ok(Some(t_main("mainEmulatorSetup.bios.mgba", None)));
    }
    Ok(None)
}
