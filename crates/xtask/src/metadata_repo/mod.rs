//! The metadata repository's own scripts (the port of metadata-repo/scripts): the rules of the PlayOut-metadata
//! repository, where corrections to game metadata and the recompilations added in PlayOut are published.
//!
//! - [`validate`]: the checks of one `games/<key>.json` or `recomps/<owner>__<repo>.json` file;
//! - [`build_all`]: `cargo xtask metadata-repo build-all [folder]` rebuilds all.json;
//! - [`check`]: `cargo xtask metadata-repo check [--root <folder>] <changed path> ...` checks a pull request.
//!
//! The repository's template (README, schemas, workflows and the original Node scripts, which its GitHub Actions
//! still run) is in crates/xtask/assets/metadata-repo; the schemas are compiled into this crate from there.

pub mod build_all;
pub mod check;
pub mod validate;

#[cfg(test)]
mod tests;

/// The repository template of the workspace at `root` (the folder the original scripts sat in).
pub fn template_dir(root: &std::path::Path) -> std::path::PathBuf {
    crate::assets_dir(root).join("metadata-repo")
}

/// `/^https:\/\/[^\s?#]+$/`: the relay address config.json may hold.
pub(crate) fn is_relay_url(text: &str) -> bool {
    match text.strip_prefix("https://") {
        Some(rest) => {
            !rest.is_empty()
                && !rest
                    .chars()
                    .any(|c| crate::js::is_js_whitespace(c) || c == '?' || c == '#')
        }
        None => false,
    }
}
