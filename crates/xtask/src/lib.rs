//! PlayOut's repository tooling, run as `cargo xtask <command>` (`cargo xtask help` lists the commands).
//!
//! This crate is the port of the original's `scripts/` folder (Node scripts run with `npm run ...`), of the
//! packaging that electron-builder did (`cargo xtask dist`, PACKAGING.md) and of the metadata repository's own
//! scripts. Each module is one original script and keeps its name: `scripts/build-systems.mjs` is
//! [`build_systems`], and so on. What stayed in another language, and why, is in notes/not-ported/tooling.md.
//!
//! The files the generators read that are not shipped with the app (the ES-DE extracts of docs/research, the
//! hand-added VR mods, the installer script, the repository templates) are in `crates/xtask/assets/` under their
//! original paths.

use std::path::{Path, PathBuf};

pub mod bench_art;
pub mod build_helpers;
pub mod build_screenshot_manifest;
pub mod build_systems;
pub mod build_systems_android;
pub mod build_systems_linux;
mod build_systems_tables;
pub mod build_vr_mods;
pub mod dist;
pub mod exe_resources;
pub mod i18n_check;
pub mod ingame_harness;
pub mod installer;
pub mod js;
pub mod make_icon;
pub mod metadata_repo;
pub mod prettier_json;
pub mod screenshot;
pub mod xml;

#[cfg(test)]
mod packaging_tests;

/// The workspace root: the folder that holds `Cargo.toml`, `resources/` and `crates/`.
///
/// `PLAYOUT_ROOT` overrides it (a copy of the tree, a CI checkout); otherwise it is two folders above this crate.
pub fn workspace_root() -> PathBuf {
    if let Some(root) = std::env::var_os("PLAYOUT_ROOT").filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

/// `crates/xtask/assets`: the tooling's own input files, under their original paths.
pub fn assets_dir(root: &Path) -> PathBuf {
    root.join("crates").join("xtask").join("assets")
}

/// The ES-DE data extracts (the original's `docs/research`).
pub fn research_dir(root: &Path) -> PathBuf {
    assets_dir(root).join("docs").join("research")
}

/// The version of the workspace (`[workspace.package] version`, the original's package.json `version`).
pub fn workspace_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
