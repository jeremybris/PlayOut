//! `cargo xtask installer`: the Windows installer of the Rust version (PACKAGING.md, section 3).
//!
//! It makes the package (`cargo xtask dist`), then lets electron-builder wrap that folder in the NSIS installer the
//! Electron version had: the same app id, install folder, uninstall entry and command line, so it replaces an
//! installed PlayOut and PlayOut's updater can start it. electron-builder is pinned with everything it needs by the
//! lock file in assets/installer-tool and is installed into target/installer-tool.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::dist::{arch_name, archive_name, installer_name, run_command, run_latest_yml, Platform};

/// The files of the pinned tool, copied from assets/installer-tool.
const TOOL_FILES: [&str; 2] = ["package.json", "package-lock.json"];

/// What the command was asked: where the packages go, and the arguments for `cargo xtask dist`.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub out: Option<PathBuf>,
    pub dist_args: Vec<String>,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut out = None;
        let mut dist_args = Vec::new();
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            dist_args.push(arg.clone());
            match arg.as_str() {
                "--archive" => {}
                // An installer must hold the program of its version, built without the builder's folders in it.
                "--no-build" => bail!("the installer always builds the program (see PACKAGING.md)"),
                "--out" => {
                    let Some(folder) = rest.next() else {
                        bail!("--out needs a value");
                    };
                    dist_args.push(folder.clone());
                    out = Some(PathBuf::from(folder));
                }
                other => bail!("unknown option {other} (see PACKAGING.md)"),
            }
        }
        dist_args.push("--installer-project".to_string());
        Ok(Options { out, dist_args })
    }
}

/// Install the pinned electron-builder into `folder` unless it is there already; returns its command line program.
fn prepare_tool(root: &Path, folder: &Path) -> Result<PathBuf> {
    let source = crate::assets_dir(root).join("installer-tool");
    let cli = folder
        .join("node_modules")
        .join("electron-builder")
        .join("cli.js");
    std::fs::create_dir_all(folder)?;
    let mut wanted = Vec::new();
    for name in TOOL_FILES {
        let bytes = std::fs::read(source.join(name))
            .with_context(|| format!("cannot read {}", source.join(name).display()))?;
        std::fs::write(folder.join(name), &bytes)?;
        wanted.extend(bytes);
    }
    // Written only once npm is done, with what it installed: a failed or interrupted run is never taken for a
    // complete one, nor an older version for the pinned one.
    let installed = folder.join("installed.txt");
    if !cli.is_file() || std::fs::read(&installed).ok().as_deref() != Some(&wanted[..]) {
        if installed.exists() {
            std::fs::remove_file(&installed)?;
        }
        // npm is a script on Windows (npm.cmd). No package of the tool runs a script of its own.
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        run_command(Command::new(npm).current_dir(folder).args([
            "ci",
            "--ignore-scripts",
            "--include=dev",
            "--no-audit",
            "--no-fund",
        ]))
        .context("the installer needs Node.js (npm)")?;
        if !cli.is_file() {
            bail!("{} is missing after npm ci", cli.display());
        }
        std::fs::write(&installed, &wanted)?;
    }
    Ok(cli)
}

/// The command.
pub fn run(root: &Path, args: &[String]) -> Result<bool> {
    if Platform::host()? != Platform::Windows {
        bail!("the installer can only be made on Windows");
    }
    let options = Options::parse(args)?;
    let cli = prepare_tool(root, &root.join("target").join("installer-tool"))?;
    let out = match options.out {
        Some(out) => std::path::absolute(out)?,
        None => root.join("dist"),
    };
    let version = crate::workspace_version();
    let installer = out.join(installer_name(version));
    // Packages of an earlier run must not pass for this one's.
    for stale in [
        installer.clone(),
        out.join(format!("{}.blockmap", installer_name(version))),
        out.join(archive_name(Platform::Windows, version, arch_name(None))),
        out.join("latest.yml"),
    ] {
        if stale.exists() {
            std::fs::remove_file(&stale)
                .with_context(|| format!("cannot replace {}", stale.display()))?;
        }
    }
    if !crate::dist::run(root, &options.dist_args)? {
        return Ok(false);
    }
    let mut builder = Command::new("node");
    // The program is not signed: a certificate the environment names for another project is not used.
    for name in [
        "CSC_LINK",
        "CSC_KEY_PASSWORD",
        "WIN_CSC_LINK",
        "WIN_CSC_KEY_PASSWORD",
    ] {
        builder.env_remove(name);
    }
    run_command(
        builder
            .arg(&cli)
            .arg("--projectDir")
            .arg(&out)
            .arg("--prepackaged")
            .arg(out.join(Platform::Windows.unpacked_name()))
            .args(["--win", "nsis", "--publish", "never"]),
    )?;
    if !installer.is_file() {
        bail!("electron-builder wrote no {}", installer.display());
    }
    println!("installer: {}", installer.display());
    run_latest_yml(&[installer.to_string_lossy().into_owned()])
}

#[cfg(test)]
#[path = "installer_tests.rs"]
mod installer_tests;
