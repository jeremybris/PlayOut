//! Deleting a folder of PlayOut's without ever reaching the user's Emulation folder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A folder with one of these names is the user's, wherever it is.
const KEPT_NAMES: [&str; 2] = ["Emulation", "roms"];
/// What emulators ship in their own roms folder: a `roms` folder with nothing else in it is empty.
const SHIPPED_IN_ROMS: [&str; 1] = ["dir.txt"];

pub fn is_kept_name(name: &str) -> bool {
    KEPT_NAMES
        .iter()
        .any(|kept| kept.eq_ignore_ascii_case(name))
}

/// The paths never to touch.
#[derive(Debug, Default)]
pub struct Guard {
    /// In the form [`compare_key`] gives.
    paths: Vec<String>,
    /// Folders of PlayOut's that lie in (or are) a guarded one.
    dropped: Vec<String>,
}

/// A path as text that is equal for the same folder: absolute, one kind of slash, one case.
fn compare_key(path: &Path) -> String {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let text = full.to_string_lossy().replace('/', "\\");
    // What canonicalize gives: \\?\C:\x, \\?\UNC\server\share\x.
    let text = match text.strip_prefix("\\\\?\\UNC\\") {
        Some(share) => format!("\\\\{share}"),
        None => text.strip_prefix("\\\\?\\").unwrap_or(&text).to_string(),
    };
    let text = text.trim_end_matches('\\');
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.to_string()
    }
}

/// The path as it is written and as it resolves: a folder may be reached through a junction, a drive made with subst or
/// a short 8.3 name.
fn both_keys(path: &Path) -> Vec<String> {
    let mut keys = vec![compare_key(path)];
    if let Ok(real) = fs::canonicalize(path) {
        let real = compare_key(&real);
        if !keys.contains(&real) {
            keys.push(real);
        }
    }
    keys
}

fn is_in(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

impl Guard {
    /// `paths`, as they are written and as they resolve. `own`: PlayOut's folders. One of them inside a guarded path
    /// (PlayOut put into the Emulation folder, or an old roms folder taken over beside PlayOut.exe) would guard
    /// PlayOut from itself: that path is then not guarded as a whole, and [`Guard::is_dropped`] tells the caller to
    /// delete only what it knows by name there.
    pub fn new(paths: &[PathBuf], own: &[&Path]) -> Self {
        let own: Vec<Vec<String>> = own.iter().map(|path| both_keys(path)).collect();
        let mut guard = Guard::default();
        for path in paths {
            let keys = both_keys(path);
            let mut holds_own = false;
            for own in &own {
                if own.iter().any(|own| keys.iter().any(|key| is_in(own, key))) {
                    holds_own = true;
                    guard.dropped.extend(own.iter().cloned());
                }
            }
            if !holds_own {
                guard.paths.extend(keys);
            }
        }
        guard
    }

    pub fn is_dropped(&self, own: &Path) -> bool {
        self.dropped.contains(&compare_key(own))
    }

    /// `real`: the same path with its folder resolved.
    fn protects(&self, path: &Path, real: &Path) -> bool {
        [path, real].into_iter().any(|path| {
            let key = compare_key(path);
            self.paths.iter().any(|guarded| is_in(&key, guarded))
        })
    }
}

/// What a sweep left.
#[derive(Debug, Default)]
pub struct Sweep {
    /// Kept on purpose.
    pub kept: Vec<PathBuf>,
    /// Could not be deleted.
    pub failed: Vec<PathBuf>,
}

/// Delete every one of `targets` (files, folders or links; one that is not there is fine). `allowed`: a file that goes
/// although it lies in a guarded folder (the favourites file).
pub fn sweep_all(targets: &[PathBuf], guard: &Guard, allowed: impl Fn(&Path) -> bool) -> Sweep {
    let mut sweep = Sweep::default();
    for target in targets {
        if allowed(target) {
            // Only ever a file.
            let is_file = fs::symlink_metadata(target).is_ok_and(|meta| meta.is_file());
            if is_file && !sweep.delete(target, |path| fs::remove_file(path)) {
                sweep.failed.push(target.clone());
            }
            continue;
        }
        // Links are never followed below a target, so only its own folder has to be resolved.
        let real = match (target.parent(), target.file_name()) {
            (Some(dir), Some(name)) => fs::canonicalize(dir)
                .map(|dir| dir.join(name))
                .unwrap_or_else(|_| target.clone()),
            _ => target.clone(),
        };
        sweep.remove(target, &real, guard);
    }
    sweep
}

impl Sweep {
    /// Whether `path` is gone.
    fn remove(&mut self, path: &Path, real: &Path, guard: &Guard) -> bool {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => {
                self.failed.push(path.to_path_buf());
                return false;
            }
        };
        if guard.protects(path, real) {
            self.kept.push(path.to_path_buf());
            return false;
        }
        // Junctions and symbolic links: only the link, never what it leads to.
        if meta.file_type().is_symlink() {
            // remove_dir removes a link to a folder (without looking inside), remove_file one to a file.
            return self.delete_or_fail(path, |path| {
                fs::remove_dir(path).or_else(|_| fs::remove_file(path))
            });
        }
        if !meta.is_dir() {
            return self.delete_or_fail(path, |path| fs::remove_file(path));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if is_kept_name(&name) && !(name.eq_ignore_ascii_case("roms") && holds_no_roms(path)) {
            self.kept.push(path.to_path_buf());
            return false;
        }
        let Ok(entries) = fs::read_dir(path) else {
            self.failed.push(path.to_path_buf());
            return false;
        };
        let mut empty = true;
        for entry in entries {
            match entry {
                Ok(entry) => {
                    empty &= self.remove(&entry.path(), &real.join(entry.file_name()), guard)
                }
                Err(_) => empty = false,
            }
        }
        // Something in it was kept, or is told already.
        empty && self.delete_or_fail(path, |path| fs::remove_dir(path))
    }

    fn delete_or_fail(&mut self, path: &Path, delete: impl Fn(&Path) -> io::Result<()>) -> bool {
        let gone = self.delete(path, delete);
        if !gone {
            self.failed.push(path.to_path_buf());
        }
        gone
    }

    fn delete(&self, path: &Path, delete: impl Fn(&Path) -> io::Result<()>) -> bool {
        // A program that just ended (or a virus scanner) holds a file a moment longer. Many files held at once are not
        // that: only the first ones are waited for.
        let tries = if self.failed.len() < 5 { 12 } else { 1 };
        for attempt in 0..tries {
            match delete(path) {
                Ok(()) => return true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
                Err(_) => clear_read_only(path),
            }
            if delete(path).is_ok() {
                return true;
            }
            if attempt + 1 < tries {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        false
    }
}

/// Windows refuses to delete a read-only file or folder.
#[allow(clippy::permissions_set_readonly_false)]
fn clear_read_only(path: &Path) {
    #[cfg(windows)]
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut permissions = meta.permissions();
        // Of a link, set_permissions would change the target's.
        if permissions.readonly() && !meta.file_type().is_symlink() {
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// Whether a `roms` folder has nothing of the user's in it. One that cannot be read has.
fn holds_no_roms(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        let name = entry.file_name();
        let shipped = SHIPPED_IN_ROMS
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&name.to_string_lossy()));
        let nothing = if kind.is_dir() {
            holds_no_roms(&entry.path())
        } else {
            kind.is_file() && shipped
        };
        if !nothing {
            return false;
        }
    }
    true
}
