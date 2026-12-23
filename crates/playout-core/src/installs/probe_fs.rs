//! Folder-size probe shared by the state-only stores (Epic, Xbox, Ubisoft): the install folder's growth is the only
//! progress signal they offer. Bounded depth, never fails on an unreadable folder.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::util::fs::{list_dir, stat_safe};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirSizeOptions {
    /// Top-level entry names to skip (Epic's `.egstore`).
    pub exclude: Option<Vec<String>>,
    /// Maximum depth below the root (default 12).
    pub max_depth: Option<usize>,
    /// Stop counting after this many files (default 200 000) so a huge tree cannot stall a probe.
    pub max_files: Option<usize>,
}

/// Total size in bytes of the files under `root`, 0 when it does not exist.
pub async fn dir_size(root: impl AsRef<Path>, options: DirSizeOptions) -> i64 {
    let exclude: HashSet<String> = options
        .exclude
        .unwrap_or_default()
        .iter()
        .map(|name| name.to_lowercase())
        .collect();
    let max_depth = options.max_depth.unwrap_or(12);
    let max_files = options.max_files.unwrap_or(200_000);
    let mut total: i64 = 0;
    let mut files: usize = 0;
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.as_ref().to_path_buf(), 0));
    while files < max_files {
        let Some((dir, depth)) = queue.pop_front() else {
            break;
        };
        for entry in list_dir(&dir).await {
            if depth == 0 && exclude.contains(&entry.name.to_lowercase()) {
                continue;
            }
            let path = dir.join(&entry.name);
            if entry.is_directory() {
                if depth < max_depth {
                    queue.push_back((path, depth + 1));
                }
            } else if entry.is_file() {
                files += 1;
                let size = stat_safe(&path).await.map_or(0, |stats| stats.len());
                total = total.saturating_add(i64::try_from(size).unwrap_or(i64::MAX));
                if files >= max_files {
                    break;
                }
            }
        }
    }
    total
}
