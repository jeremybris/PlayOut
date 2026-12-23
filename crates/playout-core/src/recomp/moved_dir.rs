//! Finding an installed recompilation's folder again after it was renamed or moved by hand (port of
//! `src/main/recomp/moved-dir.ts`).

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use playout_shared::recomp::InstalledRecomp;

use super::install::{is_absolute_path, safe_recomp_id};
use crate::util::fs::list_dir;
use crate::util::paths::{is_inside, normalize_path, resolve};
use crate::util::real_fs::promises as fs;

pub(crate) async fn is_dir(p: impl AsRef<Path>) -> bool {
    fs::metadata(p.as_ref()).await.is_ok_and(|st| st.is_dir())
}

async fn is_file(p: impl AsRef<Path>) -> bool {
    fs::metadata(p.as_ref()).await.is_ok_and(|st| st.is_file())
}

/// What [`find_moved_recomp_dir`] reads of an installed record (the TS `Pick<InstalledRecomp, 'id' | 'dir' | 'exe'>`).
/// A `&InstalledRecomp` converts into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovedRecompRef<'a> {
    pub id: &'a str,
    pub dir: &'a str,
    pub exe: Option<&'a str>,
}

impl<'a> From<&'a InstalledRecomp> for MovedRecompRef<'a> {
    fn from(rec: &'a InstalledRecomp) -> Self {
        MovedRecompRef {
            id: &rec.id,
            dir: &rec.dir,
            exe: rec.exe.as_deref(),
        }
    }
}

impl<'a> From<&MovedRecompRef<'a>> for MovedRecompRef<'a> {
    fn from(rec: &MovedRecompRef<'a>) -> Self {
        *rec
    }
}

/// `basename(path)`, as text ('' when the path has no name).
fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn same_component(a: &Component<'_>, b: &Component<'_>) -> bool {
    let (a, b) = (
        a.as_os_str().to_string_lossy(),
        b.as_os_str().to_string_lossy(),
    );
    if cfg!(windows) {
        // Node's win32 `relative` compares without case.
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// The top folder of `file` under `root` when `file` is in a folder of `root` (`relative(root, file)` is neither
/// absolute nor starts with "..", and has a separator): that folder's name.
fn top_folder_under(root: &Path, file: &Path) -> Option<String> {
    let root_parts: Vec<Component<'_>> = root.components().collect();
    let file_parts: Vec<Component<'_>> = file.components().collect();
    if file_parts.len() < root_parts.len() + 2 {
        return None;
    }
    if !root_parts
        .iter()
        .zip(&file_parts)
        .all(|(a, b)| same_component(a, b))
    {
        return None;
    }
    let top = file_parts[root_parts.len()]
        .as_os_str()
        .to_string_lossy()
        .into_owned();
    (!top.is_empty() && top != "..").then_some(top)
}

/// `join(dir, rel)` for a stored relative program path.
// PORT-NOTE: split on either separator (Node's win32 `join` does; a stored "bin\game.exe" must also be found by a
// build for a system whose separator is '/').
fn join_relative(dir: &Path, rel: &str) -> PathBuf {
    let mut out = dir.to_path_buf();
    for part in rel.split(['/', '\\']).filter(|p| !p.is_empty()) {
        out.push(part);
    }
    out
}

fn only(mut list: Vec<PathBuf>) -> Option<PathBuf> {
    if list.len() == 1 {
        list.pop()
    } else {
        None
    }
}

fn shown(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

/// Where an installed recompilation's folder is now, when its stored folder is gone (renamed or moved by hand inside
/// the Recompilations folder): None when the stored folder is there, or no single folder can be told apart as its
/// own.
///
/// Tried in order, never a folder another recompilation's record owns (`claimed`) or PlayOut's own `.playout`
/// (a stored folder that is there but outside `root` is looked for by 2 and 3 only):
/// 1. the program the user chose, when it is inside the Recompilations folder (its top folder there);
/// 2. a folder ending in the recompilation's id, "(owner-repo)", as PlayOut names them;
/// 3. a folder with the stored folder's name (the Recompilations folder itself moved);
/// 4. the one folder holding its program (a relative program path).
pub async fn find_moved_recomp_dir<'a>(
    rec: impl Into<MovedRecompRef<'a>>,
    root: impl AsRef<Path>,
    claimed: &[String],
) -> Option<String> {
    let rec = rec.into();
    let root = root.as_ref();
    // Still there, but in another PlayOut's Recompilations folder (this one was copied from it): the copy here is this
    // PlayOut's, when its name says it is the one.
    let elsewhere = is_dir(rec.dir).await;
    if elsewhere && is_inside(root, rec.dir) {
        return None;
    }
    if !is_dir(root).await {
        return None;
    }
    let taken: HashSet<String> = claimed.iter().map(normalize_path).collect();
    let free = |dir: &Path| -> bool {
        !taken.contains(&normalize_path(dir)) && base_name(dir) != ".playout"
    };
    let root_resolved = resolve(root);
    let exe = rec.exe.filter(|e| !e.is_empty() && !elsewhere);

    if let Some(exe) = exe {
        if is_absolute_path(exe) && is_file(exe).await {
            if let Some(top) = top_folder_under(&root_resolved, &resolve(exe)) {
                let dir = root_resolved.join(top);
                if free(&dir) && is_dir(&dir).await {
                    return Some(shown(dir));
                }
            }
        }
    }

    let mut subdirs: Vec<PathBuf> = Vec::new();
    for d in list_dir(root).await {
        if d.is_directory() {
            let dir = root_resolved.join(&d.name);
            if free(&dir) {
                subdirs.push(dir);
            }
        }
    }

    let suffix = format!("({})", safe_recomp_id(rec.id)).to_lowercase();
    let by_suffix = only(
        subdirs
            .iter()
            .filter(|d| base_name(d).to_lowercase().ends_with(&suffix))
            .cloned()
            .collect(),
    );
    if let Some(dir) = by_suffix {
        return Some(shown(dir));
    }

    // The stored folder may be another PC's or drive's path: its last segment, either separator.
    // PORT-NOTE: always Windows' rules (the TS used the platform's `basename`): the record holds a Windows path.
    let separators: &[char] = &['/', '\\'];
    let old_name = rec
        .dir
        .trim_end_matches(separators)
        .rsplit(separators)
        .next()
        .unwrap_or("")
        .to_lowercase();
    let by_name = only(
        subdirs
            .iter()
            .filter(|d| base_name(d).to_lowercase() == old_name)
            .cloned()
            .collect(),
    );
    if let Some(dir) = by_name {
        return Some(shown(dir));
    }

    if let Some(exe) = exe {
        if !is_absolute_path(exe) {
            let mut holding: Vec<PathBuf> = Vec::new();
            for d in &subdirs {
                if is_file(join_relative(d, exe)).await {
                    holding.push(d.clone());
                }
            }
            return only(holding).map(shown);
        }
    }
    None
}
