//! NTFS directory junctions for the emulator setup (docs/emulator-setup.md, "General rules"; port of
//! `src/main/emulator-setup/junction.ts`). A junction is used where a partial config would lose the emulator's
//! defaults: the emulator keeps writing into its own folder, and the folder is a link into the data Emulation folder.
//!
//! Safety: a junction is only ever removed as a link (unlink/rmdir of the link itself), never recursively, so nothing
//! is deleted through it.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};

use crate::emulation::emulation_move::{fs_hooks, LinkKind};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{error_code, rename_retry, RenameFn, RenameRetryOptions, Stats};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};

/// The file calls the TypeScript tests replaced with `vi.spyOn(fs.promises, ...)`: `rename` and `readdir`.
///
/// PORT-NOTE: this seam is new. The hooks are per thread (a `#[tokio::test]` runs its whole runtime on the test's
/// thread, so tests running side by side never see each other's); outside tests there are none.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    use futures::future::BoxFuture;

    pub type RenameHook =
        Arc<dyn Fn(PathBuf, PathBuf) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;
    pub type ReaddirHook =
        Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<Vec<OsString>>> + Send + Sync>;

    #[derive(Clone, Default)]
    pub struct Hooks {
        pub rename: Option<RenameHook>,
        pub readdir: Option<ReaddirHook>,
    }

    thread_local! {
        static HOOKS: RefCell<Hooks> = RefCell::new(Hooks::default());
    }

    /// Removes the hooks when dropped (`spy.mockRestore()`).
    #[must_use = "the hooks are removed when the guard is dropped"]
    pub struct HooksGuard(());

    impl Drop for HooksGuard {
        fn drop(&mut self) {
            HOOKS.with(|slot| *slot.borrow_mut() = Hooks::default());
        }
    }

    /// Replaces this thread's hooks.
    pub fn install(hooks: Hooks) -> HooksGuard {
        HOOKS.with(|slot| *slot.borrow_mut() = hooks);
        HooksGuard(())
    }

    pub(super) fn current() -> Hooks {
        HOOKS.with(|slot| slot.borrow().clone())
    }
}

/// `fs.rename`.
async fn fs_rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(hook) = test_hooks::current().rename {
        return hook(from.to_path_buf(), to.to_path_buf()).await;
    }
    tokio::fs::rename(from, to).await
}

/// `fs.readdir`: the names in a folder.
async fn fs_readdir(path: &Path) -> io::Result<Vec<OsString>> {
    #[cfg(test)]
    if let Some(hook) = test_hooks::current().readdir {
        return hook(path.to_path_buf()).await;
    }
    let mut entries = tokio::fs::read_dir(path).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name());
    }
    Ok(names)
}

/// `renameRetry`, renaming through [`fs_rename`].
async fn rename_with_retries(from: &Path, to: &Path, attempts: Option<u32>) -> io::Result<()> {
    let rename: RenameFn = Arc::new(|from: &Path, to: &Path| {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        async move { fs_rename(&from, &to).await }.boxed()
    });
    rename_retry(
        from,
        to,
        RenameRetryOptions {
            attempts,
            rename: Some(rename),
            ..RenameRetryOptions::default()
        },
    )
    .await
}

/// `{ recursive: true, force: true }`.
const RM_RECURSIVE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text: OsString = path.as_os_str().to_os_string();
    text.push(suffix);
    PathBuf::from(text)
}

/// `fs.lstat`, as Node answers it: a folder a volume is mounted on is a plain folder, not a link (taking it for one
/// would unmount the volume where a link is removed).
async fn lstat_or_null(path: &Path) -> io::Result<Option<Stats>> {
    match fs_hooks::real_lstat(path).await {
        Ok(st) => Ok(Some(st)),
        Err(err) if error_code(&err) == "ENOENT" => Ok(None),
        Err(err) => Err(err),
    }
}

/// The path without its \\?\ or \??\ prefix.
fn without_prefix(text: &str) -> &str {
    text.strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\??\"))
        .unwrap_or(text)
}

/// Normalises a path for comparison: no \\?\ or \??\ prefix, resolved, no trailing separator, lower case.
fn same_path(a: &Path, b: &Path) -> bool {
    fn norm(p: &Path) -> String {
        resolve(without_prefix(&p.to_string_lossy()))
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    }
    norm(a) == norm(b)
}

/// True when `path` is a junction (or a directory symlink): junctions are reported as symbolic links on Windows.
pub async fn is_junction(path: impl AsRef<Path>) -> anyhow::Result<bool> {
    let st = lstat_or_null(path.as_ref()).await?;
    Ok(st.is_some_and(|st| st.file_type().is_symlink()))
}

/// Removes a junction or symlink itself (never what it points at).
async fn remove_link(path: &Path) -> io::Result<()> {
    if tokio::fs::remove_file(path).await.is_ok() {
        return Ok(());
    }
    // Windows refuses unlink on a directory reparse point; rmdir (without recursion) removes only the link.
    tokio::fs::remove_dir(path).await
}

/// Node's `fs.symlink(target, path, 'junction')`: a directory junction on Windows, a symbolic link elsewhere.
pub(crate) async fn symlink_junction(target: &Path, path: &Path) -> io::Result<()> {
    fs_hooks::real_symlink(target, path, LinkKind::Junction).await
}

#[cfg(windows)]
fn is_directory_link(st: &Stats) -> bool {
    use std::os::windows::fs::FileTypeExt;
    let file_type = st.file_type();
    file_type.is_symlink() && !file_type.is_symlink_file()
}

#[cfg(not(windows))]
fn is_directory_link(_st: &Stats) -> bool {
    false
}

/// `fs.cp(from, to, { recursive: true, errorOnExist: true, force: false, verbatimSymlinks: true })`: folders are
/// walked, files copied (one that is already there is an error), links made again without being followed.
///
/// PORT-NOTE: a link to a folder is made again as a junction on Windows (Node's `cp` asks for a directory symlink,
/// which needs a privilege a junction does not).
fn copy_tree(from: PathBuf, to: PathBuf) -> BoxFuture<'static, io::Result<()>> {
    async move {
        let st = fs_hooks::real_lstat(&from).await?;
        let there = lstat_or_null(&to).await?;
        if st.is_dir() {
            match there {
                None => tokio::fs::create_dir(&to).await?,
                Some(there) if there.is_dir() => {}
                Some(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "cannot overwrite non-directory {} with directory {}",
                            to.display(),
                            from.display()
                        ),
                    ))
                }
            }
            let mut entries = tokio::fs::read_dir(&from).await?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name());
            }
            for name in names {
                copy_tree(from.join(&name), to.join(&name)).await?;
            }
            return Ok(());
        }
        if there.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("target already exists: {}", to.display()),
            ));
        }
        if st.file_type().is_symlink() {
            let target = tokio::fs::read_link(&from).await?;
            let kind = if is_directory_link(&st) {
                LinkKind::Junction
            } else {
                LinkKind::File
            };
            return fs_hooks::real_symlink(&target, &to, kind).await;
        }
        tokio::fs::copy(&from, &to).await.map(|_| ())
    }
    .boxed()
}

async fn move_entry_io(from: &Path, to: &Path) -> io::Result<()> {
    let err = match fs_rename(from, to).await {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    if error_code(&err) != "EXDEV" {
        return Err(err);
    }
    let partial = with_suffix(to, ".playout-new");
    rm(&partial, RM_RECURSIVE).await?;
    let copied = async {
        // `fs.cp` makes the folder the copy goes to when it is missing.
        if let Some(parent) = partial.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        copy_tree(from.to_path_buf(), partial.clone()).await?;
        // An antivirus scan of the files just written can hold the folder for a moment.
        rename_with_retries(&partial, to, None).await
    }
    .await;
    if let Err(copy_err) = copied {
        let _ = rm(&partial, RM_RECURSIVE).await;
        return Err(copy_err);
    }
    rm(from, RM_RECURSIVE).await
}

/// Moves one entry, copying then removing it when source and destination are on different volumes. The copy goes to
/// `<to>.playout-new` first and is renamed into place when complete, so a copy cut short (PlayOut closed meanwhile)
/// never stands at `to` as if it were whole: the next move starts that copy over.
pub async fn move_entry(from: impl AsRef<Path>, to: impl AsRef<Path>) -> anyhow::Result<()> {
    move_entry_io(from.as_ref(), to.as_ref()).await?;
    Ok(())
}

async fn exists(path: &Path) -> io::Result<bool> {
    Ok(lstat_or_null(path).await?.is_some())
}

/// How a merge_folder_into went.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct MergeResult {
    /// Files already in `to`, whose copy in `from` was set aside in <from>.playout-old (`to`'s copy wins).
    pub conflicts: u32,
    /// Entries that could not be moved (held open past the retries, a full disk) or showed up while it ran: they stay
    /// in `from`, which is then neither removed nor set aside, so a later run moves them. 0 = `from` is gone.
    pub left: u32,
}

/// Renames, riding out the short locks Windows puts on a file (antivirus, Explorer's previews) with a few retries.
async fn rename_briefly(from: &Path, to: &Path) -> io::Result<()> {
    rename_with_retries(from, to, Some(6)).await
}

/// The entry-by-entry walk of [`merge_folder_into`].
struct Merge<'a> {
    log: &'a Logger,
    label: &'a str,
    conflicts: u32,
    failed: u32,
}

impl Merge<'_> {
    fn merge(&mut self, src: PathBuf, dest: PathBuf) -> BoxFuture<'_, ()> {
        async move {
            let names = match fs_readdir(&src).await {
                Ok(names) => names,
                Err(err) => {
                    self.log.warn(format!(
                        "{}: {} could not be read ({err}); it is kept",
                        self.label,
                        src.display()
                    ));
                    self.failed += 1;
                    return;
                }
            };
            for name in names {
                let s = src.join(&name);
                let d = dest.join(&name);
                if let Err(err) = self.merge_entry(&s, &d, &dest).await {
                    self.log.warn(format!(
                        "{}: {} could not be moved ({err}); it is kept",
                        self.label,
                        s.display()
                    ));
                    self.failed += 1;
                }
            }
        }
        .boxed()
    }

    async fn merge_entry(&mut self, s: &Path, d: &Path, dest: &Path) -> io::Result<()> {
        let sst = fs_hooks::real_lstat(s).await?;
        if sst.file_type().is_symlink() {
            return remove_link(s).await;
        }
        // Followed: a link at `d` stands for the folder it points at.
        let there = tokio::fs::metadata(d).await.ok();
        if there.is_none() && lstat_or_null(d).await?.is_none() {
            tokio::fs::create_dir_all(dest).await?;
            if sst.is_dir() {
                if rename_briefly(s, d).await.is_err() {
                    // Another volume, or a file in it held open: walked, so only what is really stuck stays (and the
                    // links inside are dropped, never copied).
                    tokio::fs::create_dir_all(d).await?;
                    self.merge(s.to_path_buf(), d.to_path_buf()).await;
                }
            } else {
                move_entry_io(s, d).await?;
            }
        } else if sst.is_dir() && there.is_some_and(|there| there.is_dir()) {
            self.merge(s.to_path_buf(), d.to_path_buf()).await;
        } else {
            self.conflicts += 1;
        }
        Ok(())
    }
}

/// Moves what `from` (a real folder) holds into `to`. When `to` is missing and both are on one volume, the folder is
/// renamed whole (its links move with it, as links). Else entry by entry: names missing in `to` are moved (a folder is
/// renamed whole on one volume, else walked), folders present in both are merged (a real folder into a link's target
/// too: saves RPCS3 wrote to a real savedata folder join the saves the link points at), and a file already in `to`
/// wins. Links met in the walk (the savedata and trophy junctions) are never copied: they are removed (never what they
/// point at), since each configure makes its own at `to`. Renames ride out short locks; an entry that still cannot be
/// moved is logged and the rest still moves.
///
/// Afterwards `from` is never deleted wholesale: only its empty folders are removed (a file written into it meanwhile,
/// by a download say, is never lost). What is left is either only `from`'s copies of files `to` already had (set aside
/// as <from>.playout-old) or something not moved yet (left in `from` for the next run; `left` > 0). A junction or a
/// missing `from` is left alone. `label` starts the log lines ("RPCS3", "PS3 HDD").
pub async fn merge_folder_into(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    log: &Logger,
    label: &str,
) -> anyhow::Result<MergeResult> {
    let (from, to) = (from.as_ref(), to.as_ref());
    let st = lstat_or_null(from).await?;
    if !st.is_some_and(|st| st.is_dir() && !st.file_type().is_symlink()) {
        return Ok(MergeResult {
            conflicts: 0,
            left: 0,
        });
    }
    if !exists(to).await? {
        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match rename_briefly(from, to).await {
            Ok(()) => {
                log.info(format!(
                    "{label}: moved {} to {}",
                    from.display(),
                    to.display()
                ));
                return Ok(MergeResult {
                    conflicts: 0,
                    left: 0,
                });
            }
            Err(err) => {
                // Another volume (a roms junction to another drive), or something in it held open: entry by entry
                // below.
                log.info(format!(
                    "{label}: {} is moved entry by entry ({err})",
                    from.display()
                ));
                tokio::fs::create_dir_all(to).await?;
            }
        }
    }
    let mut walk = Merge {
        log,
        label,
        conflicts: 0,
        failed: 0,
    };
    walk.merge(from.to_path_buf(), to.to_path_buf()).await;
    let Merge {
        conflicts, failed, ..
    } = walk;
    remove_empty_folders(from.to_path_buf()).await;
    if !exists(from).await? {
        log.info(format!(
            "{label}: moved {} into {}",
            from.display(),
            to.display()
        ));
        return Ok(MergeResult { conflicts, left: 0 });
    }
    if failed == 0 && conflicts > 0 {
        // Files `to` already had are left (its copies win): set aside.
        let old = free_old_name(from).await?;
        return match rename_briefly(from, &old).await {
            Ok(()) => {
                log.warn(format!(
                    "{label}: moved {} into {}; {conflicts} file(s) already there were kept in {}",
                    from.display(),
                    to.display(),
                    old.display()
                ));
                Ok(MergeResult { conflicts, left: 0 })
            }
            Err(err) => {
                log.warn(format!(
                    "{label}: {} could not be set aside ({err})",
                    from.display()
                ));
                Ok(MergeResult { conflicts, left: 1 })
            }
        };
    }
    // Something could not be moved, or was written into `from` while this ran: left there for the next run.
    log.warn(format!(
        "{label}: moved {} into {} but for what is still in it, left there for the next try",
        from.display(),
        to.display()
    ));
    Ok(MergeResult {
        conflicts,
        left: failed.max(1),
    })
}

/// Removes the empty folders under `dir` (and `dir` itself when it ends up empty); files and links are kept.
fn remove_empty_folders(dir: PathBuf) -> BoxFuture<'static, ()> {
    async move {
        let st = lstat_or_null(&dir).await.ok().flatten();
        if !st.is_some_and(|st| st.is_dir() && !st.file_type().is_symlink()) {
            return;
        }
        for name in fs_readdir(&dir).await.unwrap_or_default() {
            remove_empty_folders(dir.join(name)).await;
        }
        // rmdir only removes an empty folder: anything still in it keeps it.
        let _ = tokio::fs::remove_dir(&dir).await;
    }
    .boxed()
}

/// A free name `<base>.playout-old`, `<base>.playout-old-2`, ...
async fn free_old_name(base: &Path) -> io::Result<PathBuf> {
    let mut name = with_suffix(base, ".playout-old");
    let mut n = 2;
    while exists(&name).await? {
        name = with_suffix(base, &format!(".playout-old-{n}"));
        n += 1;
    }
    Ok(name)
}

/// File-system calls link() makes that can fail on a host that cannot hold junctions; tests replace them.
///
/// PORT-NOTE: `symlink` has no `type` parameter: the TypeScript one only ever took 'junction'.
#[async_trait]
pub trait JunctionFs: Send + Sync {
    /// `fs.symlink(target, path, 'junction')`.
    async fn symlink(&self, target: &Path, path: &Path) -> io::Result<()>;
    /// `fs.stat(path)` (links followed).
    async fn stat(&self, path: &Path) -> io::Result<Stats>;
    /// `fs.realpath(path)`.
    async fn realpath(&self, path: &Path) -> io::Result<PathBuf>;
}

/// The real file system.
pub struct RealJunctionFs;

/// `fs.realpath`: the canonical path, without the `\\?\` Windows puts before it.
pub(crate) async fn realpath(path: &Path) -> io::Result<PathBuf> {
    let real = tokio::fs::canonicalize(path).await?;
    let text = real.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return Ok(PathBuf::from(format!(r"\\{unc}")));
    }
    if let Some(bare) = text.strip_prefix(r"\\?\") {
        return Ok(PathBuf::from(bare));
    }
    Ok(real)
}

#[async_trait]
impl JunctionFs for RealJunctionFs {
    async fn symlink(&self, target: &Path, path: &Path) -> io::Result<()> {
        symlink_junction(target, path).await
    }

    async fn stat(&self, path: &Path) -> io::Result<Stats> {
        tokio::fs::metadata(path).await
    }

    async fn realpath(&self, path: &Path) -> io::Result<PathBuf> {
        realpath(path).await
    }
}

/// Removes a stale probe left by an interrupted run: only a junction or an empty folder, never anything with data.
async fn clear_probe(probe: &Path) -> anyhow::Result<()> {
    let Some(st) = lstat_or_null(probe).await? else {
        return Ok(());
    };
    if st.file_type().is_symlink() {
        remove_link(probe).await?;
        return Ok(());
    }
    if st.is_dir() && fs_readdir(probe).await?.is_empty() {
        tokio::fs::remove_dir(probe).await?;
        return Ok(());
    }
    Err(anyhow::anyhow!(t_main(
        "mainEmulatorSetup.junction.inTheWay",
        Some(&translate_vars! { "path" => probe.to_string_lossy() }),
    )))
}

/// Creates the junction at the temporary sibling `probe` and confirms it resolves to `target`. Fails (with the probe
/// removed) when the volume cannot hold junctions: a UNC data folder, an exFAT/FAT32 drive, an unreachable mapped
/// drive.
async fn probe_junction(
    probe: &Path,
    link_path: &Path,
    target: &Path,
    jfs: &dyn JunctionFs,
) -> anyhow::Result<()> {
    let attempt = async {
        clear_probe(probe).await?;
        jfs.symlink(&resolve(target), probe).await?;
        jfs.stat(probe).await?;
        let (got, want) =
            futures::future::try_join(jfs.realpath(probe), jfs.realpath(target)).await?;
        if !same_path(&got, &want) {
            anyhow::bail!("it resolves to {}", got.display());
        }
        Ok(())
    };
    let Err(err) = attempt.await else {
        return Ok(());
    };
    if is_junction(probe).await? {
        let _ = remove_link(probe).await;
    }
    let reason = err.to_string();
    Err(err.context(t_main(
        "mainEmulatorSetup.junction.failed",
        Some(&translate_vars! {
            "link" => link_path.to_string_lossy(),
            "target" => target.to_string_lossy(),
            "reason" => reason,
        }),
    )))
}

/// What stands at the link's path before [`link`] touches it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Nothing,
    Link,
    Folder,
}

/// Makes `link_path` a directory junction to `target`:
/// - creates `target` and the parent folders of `link_path`;
/// - an existing junction is kept when it already points at `target`, otherwise only the link is removed and remade;
/// - the new junction is first made at `<link_path>.playout-new` and checked to resolve to `target`; when that fails
///   (UNC or non-NTFS data folder, unreachable drive) nothing at `link_path` is touched and a clear error is returned;
/// - a real folder at `link_path` then has its entries moved into `target` (names already in `target` are not
///   overwritten); leftovers are kept in `<link_path>.playout-old` and logged, and the emptied folder is removed;
/// - the checked junction is renamed into place;
/// - a file at `link_path` is an error.
///
/// `jfs` replaces the junction calls in tests (`None`: the real file system).
pub async fn link(
    link_path: impl AsRef<Path>,
    target: impl AsRef<Path>,
    log: &Logger,
    jfs: Option<&dyn JunctionFs>,
) -> anyhow::Result<()> {
    let (link_path, target) = (link_path.as_ref(), target.as_ref());
    let jfs: &dyn JunctionFs = jfs.unwrap_or(&RealJunctionFs);
    tokio::fs::create_dir_all(target).await?;
    if let Some(parent) = link_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let standing = match lstat_or_null(link_path).await? {
        None => Standing::Nothing,
        Some(st) if st.file_type().is_symlink() => {
            let current = tokio::fs::read_link(link_path).await.ok();
            if current.is_some_and(|current| same_path(&current, target)) {
                return Ok(());
            }
            Standing::Link
        }
        Some(st) if st.is_dir() => {
            if same_path(link_path, target) {
                return Err(anyhow::anyhow!(t_main(
                    "mainEmulatorSetup.junction.self",
                    Some(&translate_vars! { "link" => link_path.to_string_lossy() }),
                )));
            }
            Standing::Folder
        }
        Some(_) => {
            return Err(anyhow::anyhow!(t_main(
                "mainEmulatorSetup.junction.fileInTheWay",
                Some(&translate_vars! { "link" => link_path.to_string_lossy() }),
            )));
        }
    };

    // Nothing at link_path changes until a junction to target is known to work on this volume.
    let probe = with_suffix(link_path, ".playout-new");
    probe_junction(&probe, link_path, target, jfs).await?;

    match standing {
        Standing::Link => {
            let current = tokio::fs::read_link(link_path).await.ok();
            log.info(format!(
                "Re-pointing {} from {} to {}",
                link_path.display(),
                // Node's readlink answers without the \\?\ prefix.
                current.map_or_else(
                    || "?".to_string(),
                    |current| without_prefix(&current.to_string_lossy()).to_string()
                ),
                target.display()
            ));
            remove_link(link_path).await?;
        }
        Standing::Folder => {
            let mut leftovers: Vec<String> = Vec::new();
            for name in fs_readdir(link_path).await? {
                let dest = target.join(&name);
                if exists(&dest).await? {
                    leftovers.push(name.to_string_lossy().into_owned());
                    continue;
                }
                move_entry_io(&link_path.join(&name), &dest).await?;
            }
            if leftovers.is_empty() {
                tokio::fs::remove_dir(link_path).await?;
            } else {
                let old = free_old_name(link_path).await?;
                fs_rename(link_path, &old).await?;
                log.warn(format!(
                    "Kept {} item(s) from {} that already exist in {} in {}: {}",
                    leftovers.len(),
                    link_path.display(),
                    target.display(),
                    old.display(),
                    leftovers.join(", ")
                ));
            }
        }
        Standing::Nothing => {}
    }

    // Renaming a junction moves the link itself; if that is refused, make the link in place instead.
    if fs_rename(&probe, link_path).await.is_err() {
        remove_link(&probe).await?;
        jfs.symlink(&resolve(target), link_path).await?;
    }
    Ok(())
}
