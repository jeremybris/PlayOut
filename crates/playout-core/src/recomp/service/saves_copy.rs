// service.ts — "saves and their copies".

use std::path::{Path, PathBuf};

use playout_shared::recomp::{InstalledRecomp, RecompCloudState, RecompSaveSource};

use crate::recomp::cloud::{
    adopt_old_copy, old_cloud_save_dir, read_copy_meta, sync_saves, CloudSyncDeps, SyncDirection,
};
use crate::recomp::install::{safe_recomp_folder, safe_recomp_id, RecompFolderRef};
use crate::recomp::saves::{expand_save_paths, resolve_save_paths, usable_save_templates};
use crate::recomp::state::{recomp_playout_dir, RecompManifest};
use crate::save_copy::shared::{folder_names_within, path_there_within};
use crate::util::paths::normalize_path;

use super::{st_read, st_update, text, tm_err, Inner};

/// How long reading the Recompilations Saves folder may take (an Emulation folder on a drive that is gone).
const COPY_FOLDER_READ_MS: u64 = 1500;

/// `pick_copy_folder`'s answer.
pub(crate) struct CopyFolderPick {
    pub name: String,
    pub switched: bool,
}

/// `claim_copy_dir`'s answer.
pub(crate) struct ClaimedCopyDir {
    pub dir: PathBuf,
    pub switched: bool,
}

/// `saves_of`'s answer: the save folders in use (templates and real paths).
pub(crate) struct SavesInUse {
    pub templates: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub source: Option<RecompSaveSource>,
}

/// `prepare_copy`'s answer.
pub(crate) struct PreparedCopy {
    pub dir: PathBuf,
    pub fresh: bool,
}

/// JavaScript's default `Array.prototype.sort` order (UTF-16 code units).
fn js_sort(names: &mut [String]) {
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

impl Inner {
    /// The folder names in <Emulation>/Recompilations Saves, read once with a time limit: empty when it does not
    /// exist yet, None when it cannot be read in time (a disconnected network or USB drive).
    pub(crate) async fn copy_folder_names(&self) -> Option<Vec<String>> {
        folder_names_within(&self.saves_root(), COPY_FOLDER_READ_MS).await
    }

    /// Whether a file or folder is there, answered within COPY_FOLDER_READ_MS (false when it takes longer).
    pub(crate) async fn path_there(&self, p: impl AsRef<Path>) -> bool {
        path_there_within(p.as_ref(), COPY_FOLDER_READ_MS).await
    }

    /// This recompilation's copy folder name in <Emulation>/Recompilations Saves: the one chosen before (kept
    /// whatever the catalog says now), else the one already there for its id (another PC made it), else
    /// "<project name> (<safe id>)". `switched`: the folder chosen before is gone while another folder for this id
    /// is there, so that one is used: its copy did not come from the last sync here (the last-synced hash must be
    /// forgotten, a difference is a conflict). `names` None (unreadable) never switches.
    pub(crate) fn pick_copy_folder(
        &self,
        id: &str,
        rec: Option<&InstalledRecomp>,
        names: Option<&[String]>,
    ) -> CopyFolderPick {
        let safe = safe_recomp_id(id).to_lowercase();
        let ending = format!(" ({safe})");
        let mut hits: Vec<String> = names
            .unwrap_or(&[])
            .iter()
            .filter(|n| {
                let lower = n.to_lowercase();
                lower == safe || lower.ends_with(&ending)
            })
            .cloned()
            .collect();
        js_sort(&mut hits);
        let has = |n: &str| -> Option<String> {
            hits.iter()
                .find(|h| h.to_lowercase() == n.to_lowercase())
                .cloned()
        };
        let stored = rec
            .and_then(|r| r.save_copy_folder.as_deref())
            .filter(|s| !s.is_empty());
        if let Some(stored) = stored {
            if hits.is_empty() || has(stored).is_some() {
                return CopyFolderPick {
                    name: has(stored).unwrap_or_else(|| stored.to_string()),
                    switched: false,
                };
            }
            return CopyFolderPick {
                name: hits[0].clone(),
                switched: true,
            };
        }
        let wanted = match self.entry_of(id, rec) {
            Some(entry) => safe_recomp_folder(&entry),
            None => safe_recomp_folder(RecompFolderRef { id, name: "" }),
        };
        CopyFolderPick {
            name: has(&wanted)
                .or_else(|| hits.first().cloned())
                .unwrap_or(wanted),
            switched: false,
        }
    }

    /// This recompilation's copy folder (see pick_copy_folder), the folder names read now.
    pub(crate) async fn copy_dir_of(&self, id: &str, rec: Option<&InstalledRecomp>) -> PathBuf {
        let names = self.copy_folder_names().await;
        self.copy_dir_with(id, rec, names.as_deref())
    }

    /// This recompilation's copy folder, with `names` from copy_folder_names already read.
    pub(crate) fn copy_dir_with(
        &self,
        id: &str,
        rec: Option<&InstalledRecomp>,
        names: Option<&[String]>,
    ) -> PathBuf {
        self.saves_root()
            .join(self.pick_copy_folder(id, rec, names).name)
    }

    /// The copy folder a sync uses, its name stored with the record the first time (and when it switched, the
    /// last-synced hash forgotten: `switched`). Not stored while the Emulation folder cannot be read.
    pub(crate) async fn claim_copy_dir(
        &self,
        id: &str,
        rec: &InstalledRecomp,
    ) -> anyhow::Result<ClaimedCopyDir> {
        let names = self.copy_folder_names().await;
        let pick = self.pick_copy_folder(id, Some(rec), names.as_deref());
        let changed_name =
            Some(pick.name.as_str()) != rec.save_copy_folder.as_deref() || pick.switched;
        // Chosen only while the Emulation folder is there (a drive that is gone hides the folders other PCs made).
        if names.is_some() && changed_name && self.path_there(self.emulation_dir()).await {
            if pick.switched {
                self.log().info(format!(
                    "recomp saves: {id} copy folder {} is gone; using {} (a difference is a conflict)",
                    rec.save_copy_folder.as_deref().unwrap_or(""),
                    pick.name
                ));
            }
            let st = self.state().await?;
            st_update(&st, |m| {
                let Some(r) = m.installed.get_mut(id) else {
                    return;
                };
                r.save_copy_folder = Some(pick.name.clone());
                if pick.switched {
                    r.cloud.synced_hash = None;
                }
            })
            .await?;
        }
        Ok(ClaimedCopyDir {
            dir: self.saves_root().join(&pick.name),
            switched: pick.switched,
        })
    }

    /// The save folders in use (templates and real paths, index-aligned); adopts the copy's when none is known.
    pub(crate) async fn saves_of(
        &self,
        id: &str,
        rec: &InstalledRecomp,
        copy_dir: &Path,
    ) -> anyhow::Result<SavesInUse> {
        let entry = self.entry_or_stub(id, rec);
        let ctx = self.save_ctx(rec);
        let resolved = resolve_save_paths(&entry, rec, &ctx).await;
        let (mut templates, mut source) = (resolved.paths, resolved.source);
        if templates.is_empty() {
            let adopted = match read_copy_meta(copy_dir).await {
                Some(meta) => usable_save_templates(&meta.roots, &ctx),
                None => Vec::new(),
            };
            if !adopted.is_empty() {
                templates = adopted;
                source = Some(RecompSaveSource::Detected);
            }
        }
        if !templates.is_empty()
            && (source != rec.save_source || templates.join("\n") != rec.save_paths.join("\n"))
        {
            let st = self.state().await?;
            st_update(&st, |m| {
                let Some(r) = m.installed.get_mut(id) else {
                    return;
                };
                r.save_paths = templates.clone();
                r.save_source = source;
            })
            .await?;
        }
        let paths = expand_save_paths(&templates, &ctx);
        Ok(SavesInUse {
            templates,
            paths,
            source,
        })
    }

    pub(crate) async fn copy_deps(
        &self,
        templates: &[String],
        copy_dir: &Path,
        root_dir: &Path,
    ) -> anyhow::Result<CloudSyncDeps> {
        Ok(CloudSyncDeps {
            root_dir: root_dir.to_path_buf(),
            dir: copy_dir.to_path_buf(),
            machine: self.machine.clone(),
            machine_id: Some(self.own_id()),
            log: self.deps.log.clone(),
            now: Some(self.now_fn()),
            backups_dir: recomp_playout_dir(self.root().await?).join("save-backups"),
            templates: Some(templates.to_vec()),
            log_tag: None,
            extra_meta: None,
            roots_by_position: None,
        })
    }

    /// The manifest with its last-synced hashes valid for the Emulation folder in use: when it changed (Settings ›
    /// Library), every last-synced hash is forgotten first, so a copy already in the new folder that differs from
    /// the saves is a conflict for the user, never newer saves copied back over them.
    pub(crate) async fn manifest_for(&self, root_dir: &Path) -> anyhow::Result<RecompManifest> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let same_root = |stored: Option<&str>| {
            stored.is_some_and(|s| !s.is_empty() && normalize_path(s) == normalize_path(root_dir))
        };
        if same_root(m.saves_root.as_deref()) {
            return Ok(m);
        }
        st_update(&st, |mm| {
            if same_root(mm.saves_root.as_deref()) {
                return;
            }
            if mm.saves_root.as_deref().is_some_and(|s| !s.is_empty()) {
                for r in mm.installed.values_mut() {
                    r.cloud.synced_hash = None;
                    r.cloud.conflict = None;
                    r.cloud.pending = false;
                    r.cloud.error = None;
                }
            }
            mm.saves_root = Some(text(root_dir));
        })
        .await
    }

    /// The copy folder of a recompilation (claim_copy_dir), after adopting the copy an older PlayOut kept in the
    /// chosen cloud folder when there is none yet — looked for once per recompilation (old_copy_adopted), never
    /// again: a copy folder emptied later (a new Emulation folder, a copy deleted to start over) gets this PC's
    /// saves, not the old copy. The look counts as done once a copy was adopted, the copy folder holds a copy, or
    /// the cloud folder could be read (a cloud folder on a drive that is gone is looked at again next time).
    /// `fresh`: the last-synced hash must be forgotten (an adopted copy, or a switched copy folder).
    pub(crate) async fn prepare_copy(
        &self,
        id: &str,
        rec: &InstalledRecomp,
        m: &RecompManifest,
    ) -> anyhow::Result<PreparedCopy> {
        let ClaimedCopyDir { dir, switched } = self.claim_copy_dir(id, rec).await?;
        let mut adopted = false;
        let cloud_dir = m.cloud_dir.as_deref().filter(|d| !d.is_empty());
        if let Some(cloud_dir) = cloud_dir {
            if rec.old_copy_adopted != Some(true) && rec.cloud.enabled {
                adopted = adopt_old_copy(old_cloud_save_dir(cloud_dir, id), &dir, self.log()).await;
                let done = adopted
                    || self.path_there(dir.join("meta.json")).await
                    || self.path_there(dir.join("current")).await
                    || self.path_there(cloud_dir).await;
                if done {
                    let st = self.state().await?;
                    st_update(&st, |mm| {
                        if let Some(r) = mm.installed.get_mut(id) {
                            r.old_copy_adopted = Some(true);
                        }
                    })
                    .await?;
                }
            }
        }
        Ok(PreparedCopy {
            dir,
            fresh: adopted || switched,
        })
    }

    /// Bring one recompilation's saves and their copy in the Emulation folder in step; the new state is stored. A
    /// manual sync is refused while the game is being started or played: copying back would rewrite and delete save
    /// files under the running game (the copy after play runs once it closes).
    pub(crate) async fn sync_now(
        &self,
        id: &str,
        direction: SyncDirection,
    ) -> anyhow::Result<RecompCloudState> {
        self.with_lock
            .with_lock(id, || async {
                if direction == SyncDirection::Manual && self.in_use(id) {
                    return Err(tm_err("mainRecomp.saves.runningCopiedOnClose"));
                }
                let root_dir = self.emulation_dir();
                let m = self.manifest_for(&root_dir).await?;
                let Some(rec) = m.installed.get(id) else {
                    return Err(tm_err("mainRecomp.notInstalled"));
                };
                let copy = self.prepare_copy(id, rec, &m).await?;
                let mut from = rec.cloud.clone();
                if copy.fresh {
                    from.synced_hash = None;
                }
                let saves = self.saves_of(id, rec, &copy.dir).await?;
                let sync_deps = self
                    .copy_deps(&saves.templates, &copy.dir, &root_dir)
                    .await?;
                let next = sync_saves(id, &saves.paths, &from, &sync_deps, direction).await;
                let st = self.state().await?;
                st_update(&st, |mm| {
                    let Some(r) = mm.installed.get_mut(id) else {
                        return;
                    };
                    r.cloud = next.clone();
                    // The Emulation folder changed meanwhile: this result belongs to the old one (the new one
                    // starts over).
                    if normalize_path(self.emulation_dir()) != normalize_path(&root_dir) {
                        r.cloud.synced_hash = None;
                    }
                })
                .await?;
                Ok(next)
            })
            .await
    }
}
