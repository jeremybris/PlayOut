//! `cargo xtask dist`: what a Rust build needs in place of electron-builder (electron-builder.yml and
//! scripts/after-pack.cjs). PACKAGING.md is the manual; this is the code.
//!
//! The command builds the release program and gathers what PlayOut needs at run time into one folder:
//!
//! ```text
//! dist/win-unpacked/            (dist/linux-unpacked/ for a Linux target)
//!   PlayOut.exe                 (playout on Linux) the release build of crates/playout, with its icon and version
//!   LICENSE
//!   resources/                  the workspace's resources/ (PlayOut reads <folder of the program>/resources)
//! ```
//!
//! The Linux folder leaves out the helpers that are Windows programs (resources/xbox, resources/ps5pkg,
//! resources/ingame), as after-pack.cjs did. `--archive` also writes the portable package (a .zip of the folder on
//! Windows, a .tar.gz on Linux), `--installer-project` writes the two files electron-builder needs to wrap the
//! folder in the NSIS installer, and `cargo xtask latest-yml <installer>` writes the update file PlayOut's updater
//! reads.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use sha2::{Digest, Sha512};

use crate::exe_resources::{self, VersionInfo};

/// The operating systems PlayOut is packaged for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
}

impl Platform {
    /// The platform this command runs on.
    pub fn host() -> Result<Self> {
        if cfg!(windows) {
            Ok(Platform::Windows)
        } else if cfg!(target_os = "linux") {
            Ok(Platform::Linux)
        } else {
            bail!("PlayOut is packaged for Windows and Linux; pass --target <triple> to build for one of them")
        }
    }

    /// The platform of a Rust target triple ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu").
    pub fn of_target(triple: &str) -> Result<Self> {
        if triple.contains("-windows") {
            Ok(Platform::Windows)
        } else if triple.contains("-linux") && !triple.contains("android") {
            Ok(Platform::Linux)
        } else {
            bail!("{triple}: PlayOut is packaged for Windows and Linux targets")
        }
    }

    /// The name of the program in the package (electron-builder.yml `win.executableName` / `linux.executableName`).
    pub fn program_name(self) -> &'static str {
        match self {
            Platform::Windows => "PlayOut.exe",
            Platform::Linux => "playout",
        }
    }

    /// The name cargo gives the built program of crates/playout.
    pub fn built_name(self) -> &'static str {
        match self {
            Platform::Windows => "playout.exe",
            Platform::Linux => "playout",
        }
    }

    /// The folder of the gathered package inside `dist/` (electron-builder's names).
    pub fn unpacked_name(self) -> &'static str {
        match self {
            Platform::Windows => "win-unpacked",
            Platform::Linux => "linux-unpacked",
        }
    }
}

/// The folders of resources/ that hold Windows programs: left out of a Linux package (scripts/after-pack.cjs).
pub const WINDOWS_ONLY: [&str; 3] = ["xbox", "ps5pkg", "ingame"];

/// "x64" or "arm64": the architecture in the package names, from a target triple (the host's when `None`).
pub fn arch_name(target: Option<&str>) -> &'static str {
    let arch = target
        .and_then(|t| t.split('-').next())
        .unwrap_or(std::env::consts::ARCH);
    match arch {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

/// The file name of the portable package (electron-builder.yml: `portable.artifactName` and
/// `linux.artifactName`, with the archive's own extension).
pub fn archive_name(platform: Platform, version: &str, arch: &str) -> String {
    match platform {
        Platform::Windows => format!("PlayOut-{version}-portable.zip"),
        Platform::Linux => format!("PlayOut-{version}-linux-{arch}.tar.gz"),
    }
}

/// The file name of the installer (electron-builder.yml: `nsis.artifactName`).
pub fn installer_name(version: &str) -> String {
    format!("PlayOut-{version}-setup.exe")
}

/// Every file under `dir`, as '/'-separated paths relative to it, sorted.
pub fn files_under(dir: &Path) -> Result<Vec<String>> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if entry.file_type()?.is_dir() {
                walk(&entry.path(), &path, out)?;
            } else {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out)?;
    out.sort();
    Ok(out)
}

/// The files of `root`/resources a package for `platform` carries ('/'-separated, relative to resources/).
pub fn resource_files(root: &Path, platform: Platform) -> Result<Vec<String>> {
    let all = files_under(&root.join("resources"))?;
    Ok(all
        .into_iter()
        .filter(|path| {
            let top = path.split('/').next().unwrap_or("");
            platform == Platform::Windows || !WINDOWS_ONLY.contains(&top)
        })
        .collect())
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::copy(from, to)
        .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

/// Gather the package of `platform` into `dest` (emptied first): the built program `program` under its packaged
/// name, LICENSE and resources/. Returns the package's files ('/'-separated, relative to `dest`, sorted).
pub fn gather(root: &Path, program: &Path, dest: &Path, platform: Platform) -> Result<Vec<String>> {
    if !program.is_file() {
        bail!(
            "{} does not exist: build it first (cargo xtask dist without --no-build)",
            program.display()
        );
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest)
            .with_context(|| format!("cannot empty {}", dest.display()))?;
    }
    std::fs::create_dir_all(dest).with_context(|| format!("cannot create {}", dest.display()))?;
    copy_file(program, &dest.join(platform.program_name()))?;
    copy_file(&root.join("LICENSE"), &dest.join("LICENSE"))?;
    let resources = root.join("resources");
    for path in resource_files(root, platform)? {
        copy_file(&resources.join(&path), &dest.join("resources").join(&path))?;
    }
    files_under(dest)
}

/// What is wrong with the package in `dir` (nothing when it is complete): the program, the licence and the
/// resources PlayOut cannot run without, and on Linux none of the Windows helpers.
pub fn verify(dir: &Path, platform: Platform) -> Vec<String> {
    let mut problems = Vec::new();
    let mut need = |path: &str| {
        if !dir.join(path).is_file() {
            problems.push(format!("{path} is missing"));
        }
    };
    need(platform.program_name());
    need("LICENSE");
    for path in [
        "resources/icon.png",
        "resources/systems/systems.json",
        "resources/systems/find-rules.json",
        "resources/systems/mame-assets.json",
        "resources/vr/vr-mods.json",
    ] {
        need(path);
    }
    match platform {
        Platform::Windows => {
            for path in [
                "resources/ingame/PlayOutIngame64.exe",
                "resources/ingame/PlayOutOverlay64.dll",
                "resources/ingame/LICENSES.txt",
                "resources/xbox/PlayOutXbox.exe",
                "resources/xbox/LICENSES.txt",
                "resources/ps5pkg/PlayOutPs5Pkg.exe",
                "resources/ps5pkg/LICENSE",
                "resources/ps5pkg/LICENSES-THIRD-PARTY.txt",
            ] {
                need(path);
            }
        }
        Platform::Linux => {
            need("resources/systems/linux/systems.json");
            need("resources/systems/linux/find-rules.json");
            for name in WINDOWS_ONLY {
                if dir.join("resources").join(name).exists() {
                    problems.push(format!(
                        "resources/{name} is a Windows helper: it must not be in a Linux package"
                    ));
                }
            }
        }
    }
    if platform == Platform::Windows {
        let program = std::fs::read(dir.join(platform.program_name())).unwrap_or_default();
        for library in imported_libraries(&program) {
            if needs_visual_cpp(&library) {
                problems.push(format!(
                    "{} needs {library}, which Windows does not have",
                    platform.program_name()
                ));
            }
        }
    }
    problems
}

/// The file in the portable .zip that tells PlayOut it is not an installed copy, so that an update opens the release
/// page instead of starting the installer (`PORTABLE_MARKER` in crates/playout-core/src/util/paths.rs).
pub const PORTABLE_MARKER: &str = "resources/portable.txt";

/// The licences of everything linked into the program, beside it.
pub const THIRD_PARTY: &str = "LICENSES-THIRD-PARTY.txt";

/// Write the portable package of the folder `dir` to `archive`: a .zip (Windows) or a .tar.gz (Linux) whose
/// entries sit under one top folder, `top`.
pub fn write_archive(dir: &Path, archive: &Path, platform: Platform, top: &str) -> Result<()> {
    let files = files_under(dir)?;
    if let Some(parent) = archive.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let out = std::fs::File::create(archive)
        .with_context(|| format!("cannot create {}", archive.display()))?;
    match platform {
        Platform::Windows => {
            let mut zip = zip::ZipWriter::new(out);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .large_file(true);
            for path in &files {
                zip.start_file(format!("{top}/{path}"), options)?;
                let mut file = std::fs::File::open(dir.join(path))?;
                std::io::copy(&mut file, &mut zip)?;
            }
            zip.start_file(format!("{top}/{PORTABLE_MARKER}"), options)?;
            zip.write_all(b"This is the portable PlayOut. Keep this file: with it, PlayOut does not try to update itself with the installer.\r\n")?;
            zip.finish()?.flush()?;
        }
        Platform::Linux => {
            let gz = flate2::write::GzEncoder::new(out, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            for path in &files {
                let mut file = std::fs::File::open(dir.join(path))?;
                let mut header = tar::Header::new_gnu();
                header.set_size(file.metadata()?.len());
                // The program is the only file that must be executable (the archive may be written on Windows,
                // where no file carries that bit).
                header.set_mode(if path == platform.program_name() {
                    0o755
                } else {
                    0o644
                });
                header.set_mtime(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                );
                header.set_cksum();
                tar.append_data(&mut header, format!("{top}/{path}"), &mut file)?;
            }
            tar.into_inner()?.finish()?.flush()?;
        }
    }
    Ok(())
}

/// The text of `latest.yml` for an installer: what electron-builder wrote beside it and PlayOut's updater reads
/// (crates/playout-core/src/host/updater.rs: version, files[url, sha512, size], path, sha512, releaseDate).
/// `sha512`: the base64 digest of the installer; `release_date`: an ISO time.
pub fn latest_yml(
    version: &str,
    file_name: &str,
    sha512: &str,
    size: u64,
    release_date: &str,
) -> String {
    format!(
        "version: {version}\nfiles:\n  - url: {file_name}\n    sha512: {sha512}\n    size: {size}\npath: {file_name}\nsha512: {sha512}\nreleaseDate: '{release_date}'\n"
    )
}

/// Written behind the version in latest.yml. PlayOut 0.9.137 and older need a fresh installation, and this is the only
/// text of a release they show when their "Check for updates" is pressed. Everything after `+` counts for nothing when
/// versions are compared (only letters, digits, dots and hyphens are allowed there), and later versions do not show it
/// (`shown_version`, crates/playout-core/src/host/updater.rs). The installer then asks (installer-rust.nsh,
/// playoutFreshInstallPrompt).
pub const FRESH_INSTALL_NOTE: &str = "+Fresh-installation-required";

/// The base64 SHA-512 of a file and its size.
pub fn sha512_base64(file: &Path) -> Result<(String, u64)> {
    let mut input =
        std::fs::File::open(file).with_context(|| format!("cannot read {}", file.display()))?;
    let mut hasher = Sha512::new();
    let size = std::io::copy(&mut input, &mut hasher)?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(hasher.finalize()),
        size,
    ))
}

/// The version in an installer's file name ("PlayOut-0.9.137-setup.exe" -> "0.9.137").
pub fn version_of_installer(file_name: &str) -> Option<&str> {
    file_name
        .strip_prefix("PlayOut-")?
        .strip_suffix("-setup.exe")
        .filter(|v| !v.is_empty())
}

/// `cargo xtask latest-yml <installer> [--version <v>]`: write latest.yml beside the installer.
pub fn run_latest_yml(args: &[String]) -> Result<bool> {
    let mut version: Option<String> = None;
    let mut installer: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                version = Some(
                    args.get(i + 1)
                        .cloned()
                        .ok_or_else(|| anyhow!("--version needs a value"))?,
                );
                i += 1;
            }
            other if other.starts_with("--") => bail!("unknown option {other}"),
            other => installer = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    let installer = installer
        .ok_or_else(|| anyhow!("usage: cargo xtask latest-yml <installer.exe> [--version <v>]"))?;
    let name = installer
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("{} is not a file", installer.display()))?;
    // The updater downloads `url` from the release's assets, where GitHub stores the name as given; a name with
    // a space would not be found under it.
    if name.contains(char::is_whitespace) {
        bail!("{name}: the installer's file name must have no spaces");
    }
    let version = match version {
        Some(version) => version,
        None => version_of_installer(&name)
            .map(str::to_string)
            .unwrap_or_else(|| crate::workspace_version().to_string()),
    };
    let version = if version.contains('+') {
        version
    } else {
        format!("{version}{FRESH_INSTALL_NOTE}")
    };
    let (sha512, size) = sha512_base64(&installer)?;
    let text = latest_yml(
        &version,
        &name,
        &sha512,
        size,
        &crate::build_screenshot_manifest::now_iso(),
    );
    let target = installer.with_file_name("latest.yml");
    std::fs::write(&target, text).with_context(|| format!("cannot write {}", target.display()))?;
    println!("{} (PlayOut {version}, {size} bytes)", target.display());
    Ok(true)
}

/// The two files electron-builder needs to wrap an already built folder in PlayOut's NSIS installer
/// (`electron-builder --prepackaged`): (package.json, electron-builder.yml). `installer_nsh`: the path of
/// installer.nsh as the configuration names it; `icon`: the path of icon.ico.
pub fn installer_project(version: &str, installer_nsh: &str, icon: &str) -> (String, String) {
    // Single-quoted, so that no character of a folder's name means anything to YAML.
    let quoted = |path: &str| format!("'{}'", path.replace('\'', "''"));
    let (installer_nsh, icon) = (quoted(installer_nsh), quoted(icon));
    let package = serde_json::json!({
        "name": "playout",
        "productName": "PlayOut",
        "version": version,
        "description": "Console-style game launcher",
        "author": "Jeremy Bristol",
        "license": "SEE LICENSE IN LICENSE"
    });
    let yml = format!(
        "# Written by `cargo xtask dist --installer-project`: wraps the folder `cargo xtask dist` gathered in PlayOut's\n\
         # NSIS installer (PACKAGING.md). The values are those of the Electron build's electron-builder.yml.\n\
         appId: com.playout.app\n\
         productName: PlayOut\n\
         copyright: Copyright © 2026 Jeremy Bristol\n\
         directories:\n\
         \x20 output: .\n\
         win:\n\
         \x20 executableName: PlayOut\n\
         \x20 icon: {icon}\n\
         \x20 target:\n\
         \x20   - target: nsis\n\
         \x20     arch: [x64]\n\
         nsis:\n\
         \x20 artifactName: ${{productName}}-${{version}}-setup.${{ext}}\n\
         \x20 shortcutName: ${{productName}}\n\
         \x20 uninstallDisplayName: ${{productName}}\n\
         \x20 createDesktopShortcut: always\n\
         # elevate.exe was for the Electron updater; the Rust one asks Windows itself (host/updater.rs).\n\
         \x20 packElevateHelper: false\n\
         \x20 oneClick: false\n\
         \x20 allowToChangeInstallationDirectory: true\n\
         \x20 include: {installer_nsh}\n\
         # electron-builder will not start without a version. Nothing of Electron is downloaded or packed.\n\
         electronVersion: 44.7.2\n\
         npmRebuild: false\n\
         publish:\n\
         \x20 provider: github\n\
         \x20 owner: jeremybris\n\
         \x20 repo: PlayOut\n\
         \x20 releaseType: draft\n"
    );
    (format!("{}\n", crate::js::stringify(&package, 2)), yml)
}

/// The options of `cargo xtask dist`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// `--target <triple>`: build for another target than the host.
    pub target: Option<String>,
    /// `--out <folder>`: where the packages go (default: `<root>/dist`).
    pub out: Option<PathBuf>,
    /// `--no-build`: gather the program that is already in target/.
    pub build: bool,
    /// `--no-stamp`: leave the Windows program without icon and version information.
    pub stamp: bool,
    /// `--archive`: also write the portable package.
    pub archive: bool,
    /// `--installer-project`: also write package.json and electron-builder.yml for the NSIS installer.
    pub installer_project: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut options = Options {
            target: None,
            out: None,
            build: true,
            stamp: true,
            archive: false,
            installer_project: false,
        };
        let mut i = 0;
        while i < args.len() {
            let value = |name: &str| {
                args.get(i + 1)
                    .cloned()
                    .ok_or_else(|| anyhow!("{name} needs a value"))
            };
            match args[i].as_str() {
                "--target" => {
                    options.target = Some(value("--target")?);
                    i += 1;
                }
                "--out" => {
                    options.out = Some(PathBuf::from(value("--out")?));
                    i += 1;
                }
                "--no-build" => options.build = false,
                "--no-stamp" => options.stamp = false,
                "--archive" => options.archive = true,
                "--installer-project" => options.installer_project = true,
                other => bail!("unknown option {other} (see PACKAGING.md)"),
            }
            i += 1;
        }
        Ok(options)
    }
}

/// `target/[<triple>/]release` of the workspace at `root` (CARGO_TARGET_DIR is honoured).
pub fn release_dir(root: &Path, target: Option<&str>) -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    match target {
        Some(triple) => base.join(triple).join("release"),
        None => base.join("release"),
    }
}

/// The cargo to run: the one that runs this command (`CARGO`), else `cargo` on PATH.
pub fn cargo() -> Command {
    Command::new(
        std::env::var_os("CARGO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "cargo".into()),
    )
}

/// The compiler flags of a package's program: [`private_paths_flags`], and on Windows the Visual C++ runtime inside
/// the program. Windows does not come with that runtime, and Electron brought its own.
pub fn build_flags(
    root: &Path,
    home: Option<&Path>,
    existing: Option<&str>,
    platform: Platform,
) -> String {
    let flags = private_paths_flags(root, home, existing);
    match platform {
        Platform::Windows => format!("{flags}\x1f-Ctarget-feature=+crt-static"),
        Platform::Linux => flags,
    }
}

/// Whether `library` belongs to the Visual C++ runtime, which a PC only has when some program installed it.
fn needs_visual_cpp(library: &str) -> bool {
    let library = library.to_ascii_lowercase();
    ["vcruntime", "msvcp", "vcomp", "concrt"]
        .iter()
        .any(|name| library.starts_with(name))
}

/// The libraries a Windows program is linked to (its import table); none when `exe` is no such program.
pub fn imported_libraries(exe: &[u8]) -> Vec<String> {
    fn number(bytes: &[u8], at: usize, size: usize) -> Option<usize> {
        let part = bytes.get(at..at.checked_add(size)?)?;
        Some(part.iter().rev().fold(0, |n, b| (n << 8) | *b as usize))
    }
    fn read(exe: &[u8], found: &mut Vec<String>) -> Option<()> {
        let header = number(exe, 0x3c, 4)?;
        if exe.get(..2)? != b"MZ" || exe.get(header..header.checked_add(4)?)? != b"PE\0\0" {
            return None;
        }
        let sections = number(exe, header + 6, 2)?;
        let optional = header + 24;
        let table = optional + number(exe, header + 20, 2)?;
        // The data directories come after 112 bytes in a 64-bit program, 96 in a 32-bit one; imports are the second.
        let directories = optional
            + if number(exe, optional, 2)? == 0x20b {
                112
            } else {
                96
            };
        let offset = |address: usize| {
            (0..sections).find_map(|n| {
                let section = table + 40 * n;
                let start = number(exe, section + 12, 4)?;
                let size = number(exe, section + 16, 4)?;
                let inside = address >= start && address - start < size;
                inside.then_some(address - start + number(exe, section + 20, 4)?)
            })
        };
        let mut entry = offset(number(exe, directories + 8, 4)?)?;
        loop {
            let name = number(exe, entry + 12, 4)?;
            if name == 0 {
                return Some(());
            }
            let text = exe.get(offset(name)?..)?;
            let end = text.iter().position(|b| *b == 0)?;
            found.push(String::from_utf8_lossy(&text[..end]).into_owned());
            entry += 20;
        }
    }
    let mut found = Vec::new();
    read(exe, &mut found);
    found
}

/// The compiler flags of a package: without them the program holds the full path of every source file, and with it
/// the user name of whoever built it. Flags of the environment are kept. Separated as CARGO_ENCODED_RUSTFLAGS wants.
pub fn private_paths_flags(root: &Path, home: Option<&Path>, existing: Option<&str>) -> String {
    let mut flags: Vec<String> = existing
        .into_iter()
        .flat_map(|f| f.split('\x1f'))
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect();
    // The last match wins: the workspace may be below the home folder.
    if let Some(home) = home {
        flags.push(format!("--remap-path-prefix={}=~", home.display()));
    }
    flags.push(format!("--remap-path-prefix={}=playout", root.display()));
    flags.join("\x1f")
}

/// Run a command and fail unless it exits with 0.
pub fn run_command(command: &mut Command) -> Result<()> {
    let shown = format!("{command:?}");
    let status = command
        .status()
        .with_context(|| format!("cannot run {shown}"))?;
    if !status.success() {
        bail!(
            "{shown} exited with {}",
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "a signal".into())
        );
    }
    Ok(())
}

/// The command.
pub fn run(root: &Path, args: &[String]) -> Result<bool> {
    let options = Options::parse(args)?;
    let platform = match &options.target {
        Some(triple) => Platform::of_target(triple)?,
        None => Platform::host()?,
    };
    let version = crate::workspace_version();
    if options.build {
        let mut build = cargo();
        build
            .current_dir(root)
            .args(["build", "--release", "-p", "playout"]);
        let existing = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().or_else(|| {
            let plain = std::env::var("RUSTFLAGS").ok()?;
            Some(plain.split_whitespace().collect::<Vec<_>>().join("\x1f"))
        });
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        build.env(
            "CARGO_ENCODED_RUSTFLAGS",
            build_flags(root, home.as_deref(), existing.as_deref(), platform),
        );
        if let Some(triple) = &options.target {
            build.args(["--target", triple]);
        }
        run_command(&mut build)?;
    }
    let program = release_dir(root, options.target.as_deref()).join(platform.built_name());
    let out = options.out.clone().unwrap_or_else(|| root.join("dist"));
    let dest = out.join(platform.unpacked_name());
    gather(root, &program, &dest, platform)?;
    let triple = options.target.as_deref().unwrap_or(match platform {
        Platform::Windows => "x86_64-pc-windows-msvc",
        Platform::Linux => "x86_64-unknown-linux-gnu",
    });
    std::fs::write(
        dest.join(THIRD_PARTY),
        crate::build_helpers::program_licences(root, triple)?,
    )?;
    let files = files_under(&dest)?;
    if platform == Platform::Windows && options.stamp {
        let ico = crate::make_icon::ico_file(root);
        let bytes =
            std::fs::read(&ico).with_context(|| format!("cannot read {}", ico.display()))?;
        exe_resources::stamp(
            &dest.join(platform.program_name()),
            &bytes,
            &VersionInfo::playout(version),
        )?;
    }
    let problems = verify(&dest, platform);
    for problem in &problems {
        eprintln!("dist: {problem}");
    }
    println!(
        "dist: PlayOut {version}, {} files in {}",
        files.len(),
        dest.display()
    );
    if !problems.is_empty() {
        return Ok(false);
    }
    if options.archive {
        let arch = arch_name(options.target.as_deref());
        let archive = out.join(archive_name(platform, version, arch));
        write_archive(&dest, &archive, platform, &format!("PlayOut-{version}"))?;
        println!("dist: {}", archive.display());
    }
    if options.installer_project {
        if platform != Platform::Windows {
            bail!("--installer-project is for the Windows installer");
        }
        let assets = crate::assets_dir(root).join("build");
        let forward = |p: PathBuf| p.to_string_lossy().replace('\\', "/");
        let (package, yml) = installer_project(
            version,
            &forward(assets.join("installer-rust.nsh")),
            &forward(assets.join("icon.ico")),
        );
        std::fs::write(out.join("package.json"), package)?;
        std::fs::write(out.join("electron-builder.yml"), yml)?;
        println!(
            "dist: installer project in {} (cargo xtask installer makes the installer)",
            out.display()
        );
    }
    Ok(true)
}

#[cfg(test)]
#[path = "dist_tests.rs"]
mod dist_tests;
