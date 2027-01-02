// service.ts — "catalog and matching" and "updates".

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use playout_shared::recomp::{
    AddedRecomp, CloudRecomp, InstalledRecomp, InstalledRecompVerified, RecompCatalogFetchedAt,
    RecompEntry, RecompExeChosen, RecompImportLauncher, RecompImportProgress, RecompImportedFrom,
    RecompRowRelease, RecompSource, RecompTitle, STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::recomp_play::{recomp_added_id, recomp_only_key};
use playout_shared::types::{
    Game, GameRecompInfo, LibraryChangedPayload, LibraryChangedReason, PlayOutEvent, SourceId,
};

use crate::logger::Logger;
use crate::recomp::added::{read_added, write_added};
use crate::recomp::adopt::{
    find_unlisted_installs, follow_folder, logged_installs, program_elsewhere, program_now,
    take_moved_in, UnlistedInstalls,
};
use crate::recomp::assets::{is_installer_name, AssetHint};
use crate::recomp::catalog::{
    load_catalog, repo_key, with_extras, LoadCatalogDeps, RecompCatalog, WithExtrasOptions,
};
use crate::recomp::gamefiles::{read_developer_profile, DeveloperProfile};
use crate::recomp::import_run::{
    create_recomp_importer, unfinished_imports, ImportProcess, ImportProtectedDirs, ImportRunDeps,
    RecompImporter,
};
use crate::recomp::install::{dir_size, find_exe, key_of, not_game_reason};
use crate::recomp::match_::{
    build_title_index, match_game_to_title, recomp_info, same_recomp_info, system_group,
};
use crate::recomp::moved_dir::{find_moved_recomp_dir, is_dir};
use crate::recomp::releases::{
    fetch_releases, is_newer, is_republished, latest_release, newest_release, replaces_side_piece,
    FetchReleasesOptions, GhRelease, InstalledRelease, LatestReleaseOptions,
};
use crate::recomp::seen::{is_new, read_seen, record_known, record_seen, write_seen};
use crate::recomp::state::{
    default_cloud_state, parse_recomp_manifest, recomp_manifest_path, RecompState,
};
use crate::util::paths::{is_inside, normalize_path};

use super::{
    detach, hint_of, matchable, message, same_tag, spawn_shared, st_read, st_update, stub_entry,
    text, version_unknown, Inner, SharedJob,
};

/// An installed record as the release checks read it (`isRepublished(latest, now, hint)`).
pub(crate) fn installed_release(rec: &InstalledRecomp) -> InstalledRelease {
    InstalledRelease {
        tag: rec.tag.clone(),
        asset: Some(rec.asset.clone()),
        download_bytes: Some(rec.download_bytes),
        sha256: Some(rec.sha256.clone()),
        published_at: rec.published_at.clone(),
    }
}

fn library_changed(ids: Vec<String>) -> PlayOutEvent {
    PlayOutEvent::LibraryChanged(LibraryChangedPayload {
        reason: LibraryChangedReason::Metadata,
        game_ids: Some(ids),
        moved_to: None,
    })
}

/// What the importer (import_run.rs) is given of the service.
struct ImporterDeps {
    inner: std::sync::Weak<Inner>,
    log: Logger,
}

impl ImporterDeps {
    fn service(&self) -> anyhow::Result<Arc<Inner>> {
        self.inner
            .upgrade()
            .ok_or_else(|| anyhow!("the recompilation service is closed"))
    }
}

#[async_trait]
impl ImportRunDeps for ImporterDeps {
    async fn root(&self) -> anyhow::Result<PathBuf> {
        self.service()?.root().await
    }

    async fn state(&self) -> anyhow::Result<Arc<dyn RecompState>> {
        self.service()?.state().await
    }

    fn catalog(&self) -> Option<Arc<RecompCatalog>> {
        self.inner.upgrade().and_then(|s| s.catalog())
    }

    fn busy(&self, id: &str) -> bool {
        self.inner
            .upgrade()
            .is_some_and(|s| s.installing(id) || s.in_use(id))
    }

    async fn processes(&self) -> Option<anyhow::Result<Vec<ImportProcess>>> {
        let service = self.inner.upgrade()?;
        let processes = service.deps.processes.clone()?;
        Some(processes().await.map(|list| {
            list.into_iter()
                .map(|p| ImportProcess {
                    name: p.name,
                    path: p.path,
                })
                .collect()
        }))
    }

    /// Never moved: the Emulation folder, PlayOut's own folders, the user's profile folders.
    async fn protected_dirs(&self) -> Option<anyhow::Result<ImportProtectedDirs>> {
        let service = match self.service() {
            Ok(service) => service,
            Err(err) => return Some(Err(err)),
        };
        let home = service.home();
        let documents = service
            .deps
            .documents
            .clone()
            .unwrap_or_else(|| home.join("Documents"));
        Some(Ok(ImportProtectedDirs {
            inside: vec![
                text(service.emulation_dir()),
                text(&service.deps.exe_dir),
                text(&service.deps.user_data),
            ],
            holds: vec![
                text(&home),
                text(documents),
                text(home.join("Documents")),
                text(home.join("Desktop")),
                text(home.join("Downloads")),
                text(home.join("OneDrive")),
            ],
        }))
    }

    async fn ready(&self) -> anyhow::Result<()> {
        self.service()?.ensure_catalog().await;
        Ok(())
    }

    async fn releases_of(&self, entry: &RecompEntry) -> anyhow::Result<Vec<GhRelease>> {
        self.service()?.releases_of(entry, false).await
    }

    async fn read_profile(&self, dir: &Path) -> anyhow::Result<Option<DeveloperProfile>> {
        Ok(read_developer_profile(dir).await)
    }

    async fn after_import(&self, ids: &[String]) -> anyhow::Result<()> {
        let service = self.service()?;
        for id in ids {
            if let Err(err) = service.find_saves(id).await {
                service.log().warn(format!(
                    "recomp: looking for the saves of {id} failed ({})",
                    message(&err)
                ));
            }
        }
        service.rematch().await;
        service.changed(ids.to_vec());
        // The update check learns the imported versions (an unknown one is offered the newest release).
        let later = service.clone();
        detach(async move {
            if let Err(err) = later.check_updates(false).await {
                later.log().warn_with("recomp: update check failed", &err);
            }
        });
        Ok(())
    }

    fn emit(&self, p: RecompImportProgress) {
        if let Some(service) = self.inner.upgrade() {
            service
                .deps
                .events
                .emit(PlayOutEvent::RecompImportProgress(p));
        }
    }

    fn log(&self) -> &Logger {
        &self.log
    }

    fn now(&self) -> DateTime<Utc> {
        match self.inner.upgrade() {
            Some(service) => service.now(),
            None => Utc::now(),
        }
    }
}

impl Inner {
    pub(crate) fn cloud_list(&self) -> Vec<CloudRecomp> {
        match &self.deps.cloud {
            Some(cloud) => cloud.cloud_recomps(),
            None => Vec::new(),
        }
    }

    /// Whether the catalogs were loaded with something in them (this PC's adds alone are not a loaded catalog).
    pub(crate) fn base_loaded(&self) -> bool {
        self.m
            .lock()
            .base_catalog
            .as_ref()
            .is_some_and(|c| !c.entries.is_empty())
    }

    /// The catalog in use again: the loaded one with PlayOut's list and this PC's adds (an empty one before a load).
    pub(crate) fn compose(&self) {
        let cloud_list = self.cloud_list();
        let (base, added) = {
            let m = self.m.lock();
            (m.base_catalog.clone(), m.added.clone())
        };
        if base.is_none() && cloud_list.is_empty() && added.is_empty() {
            return;
        }
        let base = base.unwrap_or_else(|| {
            Arc::new(RecompCatalog {
                entries: IndexMap::new(),
                titles: IndexMap::new(),
                by_repo: IndexMap::new(),
                by_rl: None,
                fetched_at: RecompCatalogFetchedAt {
                    decomp_buddy: None,
                    recomplauncher: None,
                },
                offline: Vec::new(),
            })
        });
        self.set_catalog(with_extras(
            &base,
            WithExtrasOptions {
                cloud: &cloud_list,
                user: &added,
            },
        ));
    }

    pub(crate) async fn load_added(&self) {
        self.added_read
            .get_or_init(|| async {
                let list = read_added(&self.deps.user_data).await;
                self.m.lock().added = list;
                self.compose();
            })
            .await;
    }

    /// Save the list of adds and use it.
    pub(crate) async fn save_added(&self, next: Vec<AddedRecomp>) -> anyhow::Result<()> {
        self.m.lock().added = next.clone();
        write_added(&self.deps.user_data, &next).await?;
        self.compose();
        Ok(())
    }

    /// Added recompilations PlayOut's list carries now (approved): their local copy goes, the list's entry (same id,
    /// so an install keeps working) takes over.
    pub(crate) async fn tidy_added(&self) -> anyhow::Result<()> {
        let listed: HashSet<String> = self.cloud_list().into_iter().map(|r| r.id).collect();
        let added = self.m.lock().added.clone();
        let keep: Vec<AddedRecomp> = added
            .iter()
            .filter(|a| !listed.contains(&a.id))
            .cloned()
            .collect();
        if keep.len() == added.len() {
            return Ok(());
        }
        let gone: Vec<&AddedRecomp> = added.iter().filter(|a| listed.contains(&a.id)).collect();
        for a in &gone {
            self.log()
                .info(format!("recomp: {} is in PlayOut's list now", a.repo));
        }
        // Added on this PC: never marked new here once PlayOut's list carries it.
        self.note_known(gone.iter().map(|a| a.id.clone()).collect())
            .await;
        self.save_added(keep).await
    }

    /// An installed recompilation added here (or from PlayOut's list) that a catalog now lists under another id (one
    /// game of a multi-game repository, "#slug"): when the catalog has exactly one entry for that repository, the
    /// install is filed under it. Several: it stays as it is (shown as installed under its own id).
    pub(crate) async fn rekey_installs(&self) -> anyhow::Result<()> {
        let (base, added) = {
            let m = self.m.lock();
            (m.base_catalog.clone(), m.added.clone())
        };
        let Some(base) = base else {
            return Ok(());
        };
        let mut ours: HashSet<String> = added.into_iter().map(|a| a.id).collect();
        ours.extend(self.cloud_list().into_iter().map(|c| c.id));
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let mut moves: Vec<(String, String)> = Vec::new();
        for id in m.installed.keys() {
            if id.contains('#') || base.entries.contains_key(id) {
                continue;
            }
            // `/^github:(.+)$/`
            let Some(repo) = id.strip_prefix("github:").filter(|r| !r.is_empty()) else {
                continue;
            };
            if !ours.contains(id) {
                continue;
            }
            let there: &[String] = base
                .by_repo
                .get(&repo_key(playout_shared::recomp::RecompHost::Github, repo))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if there.len() == 1 && &there[0] != id && !m.installed.contains_key(&there[0]) {
                moves.push((id.clone(), there[0].clone()));
            }
        }
        if moves.is_empty() {
            return Ok(());
        }
        let log = self.log().clone();
        let todo = moves.clone();
        st_update(&st, move |mm| {
            for (from, to) in &todo {
                if !mm.installed.contains_key(from) || mm.installed.contains_key(to) {
                    continue;
                }
                let Some(mut rec) = mm.installed.shift_remove(from) else {
                    continue;
                };
                rec.id = to.clone();
                mm.installed.insert(to.clone(), rec);
                for v in mm.preferred.values_mut() {
                    if v == from {
                        *v = to.clone();
                    }
                }
                for f in mm.favorites.iter_mut() {
                    if f == from {
                        *f = to.clone();
                    }
                }
                log.info(format!(
                    "recomp: {from} is listed as {to} now; its install moved with it"
                ));
            }
        })
        .await?;
        self.changed(
            moves
                .into_iter()
                .flat_map(|(from, to)| [from, to])
                .collect(),
        );
        Ok(())
    }

    /// PlayOut's log, the older file first (it knows the versions of installs whose record is gone).
    async fn log_text(&self) -> String {
        let logs = self.deps.user_data.join("logs");
        let mut out = String::new();
        for name in ["main.old.log", "main.log"] {
            if let Ok(bytes) = tokio::fs::read(logs.join(name)).await {
                out.push_str(&String::from_utf8_lossy(&bytes));
                out.push('\n');
            }
        }
        out
    }

    async fn look_for_unlisted(
        &self,
        catalog: &RecompCatalog,
        past: &[String],
    ) -> anyhow::Result<UnlistedInstalls> {
        let root = self.root().await?;
        let m = st_read(&self.state().await?).await?;
        let listed: HashSet<String> = m.installed.keys().cloned().collect();
        let claimed: Vec<String> = m.installed.values().map(|r| r.dir.clone()).collect();
        Ok(find_unlisted_installs(&root, catalog, past, &listed, &claimed).await)
    }

    /// The old recomps.json moved into the folder while PlayOut is open: its records are taken over (the next write
    /// would replace the file with the list read at the start).
    async fn take_moved_in_list(&self, st: &Arc<dyn RecompState>) -> anyhow::Result<()> {
        let root = self.root().await?;
        let file = recomp_manifest_path(&root);
        let read = |file: PathBuf| async move {
            let text = tokio::fs::read_to_string(file).await.ok()?;
            parse_recomp_manifest(&text).ok()
        };
        let Some(there) = read(file.clone()).await else {
            return Ok(());
        };
        let mine = st_read(st).await?;
        if there
            .installed
            .keys()
            .all(|id| mine.installed.contains_key(id))
        {
            return Ok(());
        }
        // Read again while no other write of PlayOut's runs: what differs then was put there by someone else.
        let taken = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let out = taken.clone();
        st.update_async(move |mm| {
            Box::pin(async move {
                if let Some(mut there) = read(file).await {
                    // Only what has its folder here, at the place it has here.
                    let mut claimed: Vec<String> =
                        mm.installed.values().map(|r| r.dir.clone()).collect();
                    for (id, rec) in std::mem::take(&mut there.installed) {
                        if mm.installed.contains_key(&id) {
                            continue;
                        }
                        let rec = match find_moved_recomp_dir(&rec, &root, &claimed).await {
                            Some(dir) => follow_folder(&rec, Path::new(&dir))?,
                            None if is_inside(&root, &rec.dir) && is_dir(&rec.dir).await => rec,
                            None => continue,
                        };
                        claimed.push(rec.dir.clone());
                        there.installed.insert(id, rec);
                    }
                    *out.lock() = take_moved_in(mm, there);
                }
                Ok(())
            })
        })
        .await?;
        let ids = std::mem::take(&mut *taken.lock());
        if !ids.is_empty() {
            self.log().info(format!(
                "recomp: a list moved into the Recompilations folder was taken over: {}",
                ids.join(", ")
            ));
            self.changed(ids);
        }
        Ok(())
    }

    /// Folders in the Recompilations folder that no record lists (moved in by hand from another PlayOut folder, or
    /// the list was lost): the ones PlayOut recognizes are installed recompilations again (adopt.rs).
    pub(crate) async fn adopt_folders(&self) -> anyhow::Result<()> {
        let Some(catalog) = self.catalog().filter(|c| !c.entries.is_empty()) else {
            return Ok(());
        };
        let st = self.state().await?;
        self.load_seen().await;
        let mut past: Vec<String> = match &self.m.lock().seen {
            Some(seen) => seen.ids.keys().cloned().collect(),
            None => Vec::new(),
        };
        // A folder an interrupted import left here is that import's to finish or undo (read before looking: one gone
        // from the journal by then is recorded or moved back). Its recovery is not waited for: it can itself be
        // waiting for this catalog.
        let importing = unfinished_imports(&self.root().await?).await;
        if let Err(err) = self.take_moved_in_list(&st).await {
            self.log()
                .warn_with("recomp: could not take over a list moved in", &err);
        }
        let looked = self.look_for_unlisted(&catalog, &past).await?;
        if looked.found.is_empty() && looked.left_out.is_empty() {
            return Ok(());
        }
        let log = self.log_text().await;
        let logged = tokio::task::spawn_blocking(move || logged_installs(&log)).await?;
        past.extend(
            logged
                .keys()
                .filter(|id| !past.contains(id))
                .cloned()
                .collect::<Vec<_>>(),
        );
        let looked = self.look_for_unlisted(&catalog, &past).await?;
        let at = self.now_iso();
        let mut records: Vec<InstalledRecomp> = Vec::new();
        for found in looked.found {
            let dir = normalize_path(&found.dir);
            if importing
                .iter()
                .any(|(to, id)| *id == found.id || normalize_path(to) == dir)
            {
                continue;
            }
            let entry = match catalog.entries.get(&found.id) {
                Some(entry) => entry.clone(),
                None => stub_entry(&found.id, None),
            };
            let told = logged.get(&found.id).cloned().unwrap_or_default();
            let profile = read_developer_profile(&found.dir).await;
            let hint = profile
                .and_then(|p| p.start)
                .and_then(|s| s.program)
                .or_else(|| entry.exe.clone());
            let best = find_exe(&found.dir, hint.as_deref(), &entry).await;
            // The program it was last started with, when it is in the folder.
            let program = match told.program.as_deref() {
                Some(was) => match program_now(&found.dir, was).await {
                    None if told.chosen => program_elsewhere(was).await,
                    program => program,
                },
                None => None,
            };
            let is_setup = |exe: &String| {
                is_installer_name(exe)
                    || found
                        .setup
                        .as_ref()
                        .is_some_and(|s| key_of(s) == key_of(exe))
            };
            // Of one that comes as a setup program, PlayOut's own pick is that program, as after an install; the
            // game it installed here is the user's choice (else it would count as the setup program: not tracked).
            let (auto, game) = if entry.installer {
                let likely = best
                    .clone()
                    .filter(|exe| not_game_reason(&key_of(exe)).is_none());
                let game = program.clone().or(likely).filter(|exe| !is_setup(exe));
                // Without a game, whatever program there is.
                let rest = best.filter(|exe| game.is_none() || is_setup(exe));
                (found.setup.clone().or(rest), game)
            } else {
                (best.or_else(|| found.setup.clone()), None)
            };
            let (exe, exe_chosen, auto_exe) = match program {
                _ if game.is_some() => (game, Some(RecompExeChosen::User), Some(auto)),
                Some(program) if told.chosen => {
                    (Some(program), Some(RecompExeChosen::User), Some(auto))
                }
                Some(program) => (Some(program), Some(RecompExeChosen::Confirmed), None),
                None => (auto, None, None),
            };
            // The version from the log is certain; the one the project's files name is not checked.
            let known = told.tag.is_some();
            let pinned_tag = told.tag.clone().filter(|_| told.pinned);
            let tag = told.tag.or(found.told_tag);
            records.push(InstalledRecomp {
                id: found.id,
                dir: text(&found.dir),
                tag: tag.clone().unwrap_or_default(),
                // Not known, but not after it was installed: a rolling tag published again since is an update.
                published_at: told.at,
                asset: found.setup.unwrap_or_default(),
                download_bytes: 0,
                disk_bytes: None,
                sha256: String::new(),
                verified: InstalledRecompVerified::Unverified,
                exe,
                exe_chosen,
                auto_exe,
                exe_identified: None,
                image_ask_after: None,
                installed_at: at.clone(),
                updated_at: at.clone(),
                // What the release shipped is not known: everything counts as the player's (never deleted by an
                // update).
                release_files: Vec::new(),
                auto_update: false,
                game_files: IndexMap::new(),
                save_paths: Vec::new(),
                save_source: None,
                save_suggestions: None,
                save_copy_folder: None,
                old_copy_adopted: None,
                cloud: default_cloud_state(),
                prev_tag: None,
                pinned_tag,
                // The version is not known: the update check offers the newest release.
                imported: (!known).then(|| RecompImportedFrom {
                    from: RecompImportLauncher::Playout,
                    at: at.clone(),
                    from_dir: text(&found.dir),
                    version_known: false,
                }),
            });
        }
        if !looked.left_out.is_empty() {
            self.log().info(format!(
                "recomp: {} folder(s) not recognized as a recompilation, left out: {}",
                looked.left_out.len(),
                looked.left_out.join(", ")
            ));
        }
        // An install or an import of one started meanwhile writes its own record.
        records.retain(|rec| !self.busy(&rec.id));
        let ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let log = self.log().clone();
        st_update(&st, move |mm| {
            for rec in &records {
                if mm.installed.contains_key(&rec.id) {
                    continue;
                }
                log.info(format!(
                    "recomp: {} found in {} ({}); listed as installed",
                    rec.id,
                    rec.dir,
                    if rec.tag.is_empty() {
                        "version unknown"
                    } else {
                        &rec.tag
                    }
                ));
                mm.installed.insert(rec.id.clone(), rec.clone());
            }
        })
        .await?;
        self.changed(ids.clone());
        // Their sizes and save folders take a while: the library does not wait for them.
        if let Some(me) = self.arc() {
            detach(async move {
                for id in ids {
                    if me.disposed() {
                        return;
                    }
                    if let Err(err) = me.measure_adopted(&id).await {
                        me.log().warn(format!(
                            "recomp: looking for the saves of {id} failed ({})",
                            message(&err)
                        ));
                    }
                }
            });
        }
        Ok(())
    }

    /// The size on disk and the save folders of an install [`Self::adopt_folders`] listed.
    async fn measure_adopted(&self, id: &str) -> anyhow::Result<()> {
        let rec = self.require_installed(id).await?;
        let bytes = dir_size(&rec.dir).await;
        let st = self.state().await?;
        st_update(&st, |mm| {
            if let Some(r) = mm.installed.get_mut(id) {
                if r.disk_bytes.is_none() && r.dir == rec.dir {
                    r.disk_bytes = Some(bytes);
                }
            }
        })
        .await?;
        self.find_saves(id).await?;
        self.changed(vec![id.to_string()]);
        Ok(())
    }

    fn set_catalog(&self, c: RecompCatalog) {
        let index = build_title_index(&c);
        let mut map: HashMap<String, String> = HashMap::new();
        for t in c.titles.values() {
            for id in &t.entries {
                map.insert(id.clone(), t.key.clone());
            }
        }
        let mut m = self.m.lock();
        m.catalog = Some(Arc::new(c));
        m.index = Some(Arc::new(index));
        m.title_of_entry = Arc::new(map);
    }

    /// Load the catalog (`force` revalidates the cached copies), then match the library. A call without `force`
    /// shares a load that is still running; a finished load is never handed out again, so later calls load afresh.
    pub(crate) fn load_now(&self, force: bool) -> SharedJob<Arc<RecompCatalog>> {
        let mut m = self.m.lock();
        if !force {
            if let Some((_, job)) = &m.catalog_job {
                return job.clone();
            }
        }
        let Some(me) = self.arc() else {
            return spawn_shared(async { Err(anyhow!("the recompilation service is closed")) });
        };
        m.job_seq += 1;
        let seq = m.job_seq;
        m.refreshing = true;
        let job = spawn_shared(async move {
            let result = crate::main_process::caught(me.load_job(force)).await;
            let mut m = me.m.lock();
            m.refreshing = false;
            if m.catalog_job.as_ref().is_some_and(|(s, _)| *s == seq) {
                m.catalog_job = None;
            }
            drop(m);
            result
        });
        m.catalog_job = Some((seq, job.clone()));
        job
    }

    async fn load_job(&self, force: bool) -> anyhow::Result<Arc<RecompCatalog>> {
        let load_deps = LoadCatalogDeps {
            deps: self.http_cache(),
            force: Some(force),
        };
        let c = match &self.deps.load_catalog {
            Some(load) => load(load_deps).await?,
            None => load_catalog(&load_deps).await?,
        };
        self.load_added().await;
        {
            let mut m = self.m.lock();
            // An empty answer (every source offline, nothing cached) never replaces a catalog in use.
            match m.base_catalog.clone() {
                Some(base) if c.entries.is_empty() => {
                    let mut kept = (*base).clone();
                    kept.offline = c.offline.clone();
                    m.base_catalog = Some(Arc::new(kept));
                }
                _ => m.base_catalog = Some(Arc::new(c.clone())),
            }
        }
        self.compose();
        // A forced check that reached at least one catalog ends the start-up retries (the daily check covers a
        // catalog that stays unreachable); "new" marks need every catalog.
        if force && !c.entries.is_empty() && c.offline.len() < 2 {
            self.m.lock().checked_online = true;
        }
        // PlayOut's list counts as a catalog for "new"; this PC's own adds never do.
        if !c.entries.is_empty() && c.offline.is_empty() {
            let mut ids: Vec<String> = c.entries.keys().cloned().collect();
            ids.extend(self.cloud_list().into_iter().map(|r| r.id));
            self.note_seen(ids).await;
        }
        if let Err(err) = self.rekey_installs().await {
            self.log().warn_with(
                "recomp: could not move installs to their catalog entries",
                &err,
            );
        }
        if let Err(err) = self.adopt_folders().await {
            self.log().warn_with(
                "recomp: could not look for recompilation folders that are not listed",
                &err,
            );
        }
        self.log().info(format!(
            "recomp: catalog has {} recompilation(s) in {} title(s){}",
            c.entries.len(),
            c.titles.len(),
            if c.offline.is_empty() {
                String::new()
            } else {
                format!(" (offline: {})", c.offline.join(", "))
            }
        ));
        self.match_all().await?;
        self.catalog()
            .ok_or_else(|| anyhow!("the catalog could not be loaded"))
    }

    /// Catalog entries marked new (0 until the seen file was read).
    pub(crate) fn new_count(&self) -> u32 {
        let (catalog, seen) = {
            let m = self.m.lock();
            (m.catalog.clone(), m.seen.clone())
        };
        let (Some(catalog), Some(seen)) = (catalog, seen) else {
            return 0;
        };
        let at = self.now();
        catalog
            .entries
            .iter()
            .filter(|(id, e)| {
                !e.sources.contains(&RecompSource::User) && is_new(Some(&seen), id, at)
            })
            .count() as u32
    }

    pub(crate) async fn load_seen(&self) {
        self.seen_read
            .get_or_init(|| async {
                let read = read_seen(&self.seen_file).await;
                let mut m = self.m.lock();
                if m.seen.is_none() {
                    m.seen = read;
                }
            })
            .await;
    }

    /// Record recompilations this PC added as known since the baseline (never marked new here).
    pub(crate) async fn note_known(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        self.load_seen().await;
        let seen = self.m.lock().seen.clone();
        let Some(next) = record_known(seen.as_ref(), &ids) else {
            return;
        };
        self.m.lock().seen = Some(next.clone());
        if let Err(err) = write_seen(&self.seen_file, &next).await {
            self.log().warn_with(
                "recomp: could not record the added recompilations as seen",
                &err,
            );
        }
    }

    /// Record the entries of a complete catalog check (new ones are stamped now).
    async fn note_seen(&self, ids: Vec<String>) {
        self.load_seen().await;
        let seen = self.m.lock().seen.clone();
        let before = seen.as_ref().map_or(0, |s| s.ids.len());
        let next = record_seen(seen.as_ref(), &ids, &self.now_iso());
        let added = next.ids.len().saturating_sub(before);
        if added == 0 && seen.is_some() {
            return;
        }
        self.m.lock().seen = Some(next.clone());
        if let Err(err) = write_seen(&self.seen_file, &next).await {
            self.log()
                .warn_with("recomp: could not record the catalog entries seen", &err);
            return;
        }
        if before > 0 && added > 0 {
            self.log().info(format!(
                "recomp: {added} new recompilation(s) in the catalogs"
            ));
        }
    }

    pub(crate) async fn ensure_catalog(&self) -> Option<Arc<RecompCatalog>> {
        // An empty catalog (offline at start, nothing cached) is not a loaded one: try again. This PC's adds alone
        // are not one either.
        if self.base_loaded() {
            if let Some(catalog) = self.catalog() {
                return Some(catalog);
            }
        }
        match self.load_now(false).await {
            Ok(catalog) => Some(catalog),
            Err(err) => {
                self.log()
                    .warn_with("recomp: the catalog could not be loaded", &err);
                self.catalog()
            }
        }
    }

    pub(crate) fn title_for_game(&self, game: &Game) -> Option<RecompTitle> {
        let (catalog, index) = {
            let m = self.m.lock();
            (m.catalog.clone()?, m.index.clone()?)
        };
        if game.remote.is_some() {
            return None;
        }
        let stored = game
            .metadata
            .recomp
            .as_ref()
            .map(|r| r.title_key.as_str())
            .filter(|k| !k.is_empty())
            .and_then(|key| catalog.titles.get(key));
        match stored {
            Some(title) => Some(title.clone()),
            None => match_game_to_title(&matchable(game), &*catalog, &index).cloned(),
        }
    }

    /// Write metadata.recomp on every matched game (and remove it from games no longer matched).
    pub(crate) async fn match_all(&self) -> anyhow::Result<()> {
        // Never with this PC's adds alone: matching takes recompilations off every game the catalog does not list.
        let current = || {
            let m = self.m.lock();
            m.catalog.clone().zip(m.index.clone())
        };
        if current().is_none() || !self.base_loaded() || self.disposed() {
            return Ok(());
        }
        let st = self.state().await?;
        let m = st_read(&st).await?;
        // The catalog as it is now: a check may have loaded a newer one during the reads above.
        let Some((catalog, index)) = current() else {
            return Ok(());
        };
        let installed_ids: Vec<String> = m.installed.keys().cloned().collect();
        {
            let mut mm = self.m.lock();
            mm.known_installed = installed_ids.clone();
            mm.known_preferred = m.preferred.clone();
        }
        let now_iso = self.now_iso();
        let library = &self.deps.library;
        let mut changed_ids: Vec<String> = Vec::new();
        // The recompilations' own cards (dealt with below), and the library's other games of each title.
        let mut own_cards: Vec<Game> = Vec::new();
        let mut added_cards: Vec<Game> = Vec::new();
        let mut game_of_title: IndexMap<String, String> = IndexMap::new();
        for game in library.games() {
            if game.remote.is_some() {
                continue;
            }
            if recomp_only_key(&game).is_some() {
                own_cards.push(game);
                continue;
            }
            // A recompilation added from the browser: its card is that recompilation's (sync_added_cards), never
            // matched.
            if recomp_added_id(&game).is_some() {
                added_cards.push(game);
                continue;
            }
            let Some(title) = match_game_to_title(&matchable(&game), &*catalog, &index) else {
                if game.metadata.recomp.is_some() && library.clear_recomp_info(&game.id) {
                    changed_ids.push(game.id.clone());
                }
                continue;
            };
            // The game is in the library as something Play can start the recompilation from: installed, kept for
            // its recompilation, or a ROM card (an owned-only store game that is not installed does not count).
            if (game.installed || game.rom_removed.is_some() || game.source == SourceId::Rom)
                && (!game_of_title.contains_key(&title.key) || game.installed)
            {
                game_of_title.insert(title.key.clone(), game.id.clone());
            }
            let info = self.with_achievements(recomp_info(
                title,
                &installed_ids,
                m.preferred.get(&title.key).map(String::as_str),
                &now_iso,
            ));
            if same_recomp_info(game.metadata.recomp.as_ref(), &info) {
                continue;
            }
            library.apply_recomp_info(&game.id, info);
            changed_ids.push(game.id.clone());
        }
        if !changed_ids.is_empty() {
            let count = changed_ids.len();
            self.deps.events.emit(library_changed(changed_ids));
            self.log().info(format!(
                "recomp: {count} game(s) had their recompilations change"
            ));
        }
        let added_keys = self.sync_added_cards(&added_cards, &installed_ids, &now_iso);
        let mut arrived = self.sync_own_cards(
            &catalog,
            &own_cards,
            &game_of_title,
            &installed_ids,
            &m.preferred,
            &now_iso,
            &added_keys,
        );
        // A title with an added card whose original game came into the library since the last match (downloaded
        // from a paired PC): its installed recompilation waits for STARTS_BEFORE_IMAGE_ASK starts before the disc
        // image question too.
        let with_original: HashSet<String> = game_of_title.keys().cloned().collect();
        let before = self.m.lock().original_titles.clone();
        if let Some(original_titles) = before {
            for game in &added_cards {
                let Some(id) = recomp_added_id(game) else {
                    continue;
                };
                // As sync_added_cards left it: `added_cards` holds copies made before it.
                let key = library
                    .get_game(&game.id)
                    .unwrap_or_else(|| game.clone())
                    .metadata
                    .recomp
                    .map(|r| r.title_key);
                if let Some(key) = key.as_deref().filter(|k| !k.is_empty()) {
                    if with_original.contains(key)
                        && !original_titles.contains(key)
                        && installed_ids.contains(&id)
                    {
                        arrived.push(id);
                    }
                }
            }
        }
        self.m.lock().original_titles = Some(with_original);
        // A recompilation-only game's original arrived (downloaded from a paired PC): the disc image question waits
        // for STARTS_BEFORE_IMAGE_ASK starts with it, whatever the recompilation's earlier starts were.
        if !arrived.is_empty() {
            st_update(&st, move |mm| {
                for id in &arrived {
                    if let Some(r) = mm.installed.get_mut(id) {
                        r.image_ask_after = Some(STARTS_BEFORE_IMAGE_ASK);
                    }
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Recompilations added to the library from the browser: each card keeps its one recompilation (installed or
    /// not, so Play starts it once installed, Install before). Returns their title keys, by card.
    fn sync_added_cards(
        &self,
        added_cards: &[Game],
        installed_ids: &[String],
        now_iso: &str,
    ) -> IndexMap<String, String> {
        let title_of_entry = self.m.lock().title_of_entry.clone();
        let mut keys: IndexMap<String, String> = IndexMap::new();
        for game in added_cards {
            let Some(id) = recomp_added_id(game) else {
                continue;
            };
            let key = title_of_entry.get(&id).cloned().or_else(|| {
                game.metadata
                    .recomp
                    .as_ref()
                    .map(|r| r.title_key.clone())
                    .filter(|k| !k.is_empty())
            });
            let Some(key) = key else {
                continue;
            };
            let is_installed = installed_ids.contains(&id);
            // It stands for its game (no recompilation-only card beside it) once its own recompilation is
            // installed; until then another installed recompilation of the game keeps its own card, so it can be
            // played.
            if is_installed && !keys.contains_key(&key) {
                keys.insert(key.clone(), game.id.clone());
            }
            let info = self.with_achievements(GameRecompInfo {
                title_key: key,
                count: 1,
                installed: if is_installed {
                    vec![id.clone()]
                } else {
                    Vec::new()
                },
                preferred: id,
                achievements: None,
                updated_at: now_iso.to_string(),
            });
            if !same_recomp_info(game.metadata.recomp.as_ref(), &info) {
                self.deps.library.apply_recomp_info(&game.id, info);
                self.deps
                    .events
                    .emit(library_changed(vec![game.id.clone()]));
            }
        }
        keys
    }

    /// A recompilation's own card added from the browser, else None.
    pub(crate) fn added_card_of(&self, recomp_id: &str) -> Option<Game> {
        self.deps
            .library
            .games()
            .into_iter()
            .find(|g| recomp_added_id(g).as_deref() == Some(recomp_id))
    }

    /// Every recompilation's own card (Add to library), by recompilation id: one pass over the library for a list.
    pub(crate) fn added_cards(games: &[Game]) -> HashMap<String, Game> {
        let mut cards: HashMap<String, Game> = HashMap::new();
        for g in games {
            if let Some(id) = recomp_added_id(g) {
                cards.entry(id).or_insert_with(|| g.clone());
            }
        }
        cards
    }

    /// The recompilations' own library cards (RecompGames): one for each game with a recompilation installed and no
    /// other card in the library; it goes once none of its recompilations is installed (Delete on any page), and
    /// merges into the original game's card when that is added.
    ///
    /// `added_keys`: title keys of recompilations added from the browser, by their card: the game is in the library
    /// already.
    #[allow(clippy::too_many_arguments)]
    fn sync_own_cards(
        &self,
        catalog: &RecompCatalog,
        own_cards: &[Game],
        game_of_title: &IndexMap<String, String>,
        installed_ids: &[String],
        preferred: &IndexMap<String, String>,
        now_iso: &str,
        added_keys: &IndexMap<String, String>,
    ) -> Vec<String> {
        let mut arrived: Vec<String> = Vec::new();
        let Some(cards) = self.deps.recomp_games.clone() else {
            return arrived;
        };
        let title_of_entry = self.m.lock().title_of_entry.clone();
        let log = self.log();
        let mut covered: HashSet<String> = HashSet::new();
        let mut first_card: HashMap<String, String> = HashMap::new();
        // Cards whose recompilation the catalog files under another console now, with its key there.
        let mut moved: Vec<(String, String)> = Vec::new();
        // With a list missing, a console may only look changed: no card moves.
        let all_lists = catalog.offline.is_empty();
        let console_now = |id: &String| -> Option<&str> {
            let system = catalog.entries.get(id)?.system_id.as_str();
            Some(if system.is_empty() || system == "other" {
                "pc"
            } else {
                system
            })
        };
        for game in own_cards {
            let Some(stored) = recomp_only_key(game) else {
                continue;
            };
            let stored_title = catalog.titles.get(&stored);
            let made_with: &[String] = game
                .metadata
                .recomp
                .as_ref()
                .map(|r| r.installed.as_slice())
                .unwrap_or(&[]);
            // Its recompilations still installed: its title's in the catalog, the ones it was made with, and any the
            // catalog files under its key now (one catalog offline or regrouped must not take the card away while
            // one is installed).
            let mut installed_here: Vec<String> = installed_ids
                .iter()
                .filter(|id| {
                    stored_title.is_some_and(|t| t.entries.contains(id))
                        || made_with.contains(id)
                        || title_of_entry.get(id.as_str()) == Some(&stored)
                })
                .cloned()
                .collect();
            // One the catalog files under another console now is not this card's, while others of this title are.
            let other_console = |id: &String| {
                title_of_entry
                    .get(id)
                    .is_some_and(|k| *k != stored && catalog.titles.contains_key(k.as_str()))
                    && console_now(id)
                        .is_some_and(|now| system_group(now) != system_group(&game.platform_id))
            };
            let moves = !installed_here.is_empty() && installed_here.iter().all(other_console);
            if all_lists && !moves {
                installed_here.retain(|id| !other_console(id));
            }
            // The title's key now: a catalog change can file the same recompilations under another key.
            let key: String = if stored_title.is_some() && !moves {
                stored.clone()
            } else {
                installed_here
                    .iter()
                    .filter_map(|id| title_of_entry.get(id))
                    .find(|k| !k.is_empty() && catalog.titles.contains_key(k.as_str()))
                    .cloned()
                    .unwrap_or_else(|| stored.clone())
            };
            if moves && !all_lists {
                covered.insert(key);
                covered.insert(stored);
                continue;
            }
            // The key it was made under is another console's game now, whose cards do not take this one's history.
            let made_under = (!moves).then_some(&stored);
            let title = catalog.titles.get(&key);
            // The original game is in the library now: its card takes the play history (also when the last
            // recompilation was deleted in the same pass).
            // The user added one of its recompilations to the library (its own card): this card merges into that
            // one.
            if let Some(added_card) = added_keys
                .get(&key)
                .or_else(|| made_under.and_then(|k| added_keys.get(k)))
            {
                cards.absorb(&game.id, added_card);
                continue;
            }
            if let Some(original) = game_of_title
                .get(&key)
                .or_else(|| made_under.and_then(|k| game_of_title.get(k)))
            {
                log.info(format!(
                    "recomp: {} is in the library now; its recompilation's card merges into it",
                    game.title
                ));
                cards.absorb(&game.id, original);
                arrived.extend(installed_here.iter().cloned());
                continue;
            }
            if installed_here.is_empty() {
                log.info(format!(
                    "recomp: {} has no recompilation installed any more; its card leaves the library",
                    game.title
                ));
                cards.remove(&game.id);
                continue;
            }
            if moves {
                moved.push((game.id.clone(), key));
                continue;
            }
            // A second card of the same game (made under an older key): it merges into the first.
            if let Some(first) = first_card.get(&key) {
                cards.absorb(&game.id, first);
                continue;
            }
            first_card.insert(key.clone(), game.id.clone());
            covered.insert(key.clone());
            covered.insert(stored.clone());
            let matched = title.map(|title| {
                recomp_info(
                    title,
                    installed_ids,
                    preferred.get(&key).map(String::as_str),
                    now_iso,
                )
            });
            let info = match (matched, game.metadata.recomp.clone()) {
                (Some(mut matched), _) => {
                    for id in &installed_here {
                        if !matched.installed.contains(id) {
                            matched.installed.push(id.clone());
                        }
                    }
                    matched
                }
                (None, Some(mut kept)) => {
                    kept.installed = installed_here.clone();
                    kept
                }
                // A card that is a recompilation alone always carries its recompilation info (recomp_only_key reads
                // it); this arm only keeps the match total.
                (None, None) => GameRecompInfo {
                    title_key: stored.clone(),
                    count: installed_here.len() as i64,
                    preferred: installed_here[0].clone(),
                    installed: installed_here.clone(),
                    achievements: None,
                    updated_at: now_iso.to_string(),
                },
            };
            let info = self.with_achievements(info);
            if !same_recomp_info(game.metadata.recomp.as_ref(), &info) {
                self.deps.library.apply_recomp_info(&game.id, info);
                self.deps
                    .events
                    .emit(library_changed(vec![game.id.clone()]));
            }
        }
        for id in installed_ids {
            let Some(key) = title_of_entry.get(id).filter(|k| !k.is_empty()) else {
                continue;
            };
            if covered.contains(key)
                || game_of_title.contains_key(key)
                || added_keys.contains_key(key)
            {
                continue;
            }
            let Some(title) = catalog.titles.get(key) else {
                continue;
            };
            covered.insert(key.clone());
            let members: Vec<&RecompEntry> = title
                .entries
                .iter()
                .filter_map(|e| catalog.entries.get(e))
                .collect();
            let own = catalog.entries.get(id);
            let system: &str = own
                .map(|o| o.system_id.as_str())
                .unwrap_or(title.system_id.as_str());
            let art = |pick: fn(&RecompEntry) -> Option<&String>| -> Option<String> {
                own.and_then(pick)
                    .filter(|u| !u.is_empty())
                    .or_else(|| {
                        members
                            .iter()
                            .filter_map(|e| pick(e))
                            .find(|u| !u.is_empty())
                    })
                    .cloned()
            };
            let added = cards.add(super::RecompGamesAddInput {
                title_key: key.clone(),
                title: title.game.clone(),
                platform_id: if system.is_empty() || system == "other" {
                    "pc".to_string()
                } else {
                    system.to_string()
                },
                recomp: self.with_achievements(recomp_info(
                    title,
                    installed_ids,
                    preferred.get(key).map(String::as_str),
                    now_iso,
                )),
                art: super::RecompGamesArt {
                    cover: art(|e| e.cover_url.as_ref()),
                    hero: art(|e| e.hero_url.as_ref()),
                    icon: art(|e| e.icon_url.as_ref()),
                },
            });
            if let Some(added) = added {
                first_card.insert(key.clone(), added.clone());
                log.info(format!(
                    "recomp: {} is not in the library; its recompilation was added as a game ({added})",
                    title.game
                ));
            }
        }
        // The card of the right console takes the play history of the one it replaces.
        for (old, key) in moved {
            if let Some(card) = first_card.get(&key) {
                cards.absorb(&old, card);
            }
        }
        arrived
    }

    /// Match again now (after an install, an uninstall, a new preferred version), one pass at a time.
    pub(crate) fn rematch_job(&self) -> SharedJob<()> {
        let mut m = self.m.lock();
        if let Some(job) = m.matching.clone() {
            m.match_again = true;
            return job;
        }
        let Some(me) = self.arc() else {
            return spawn_shared(async { Ok(()) });
        };
        let job = spawn_shared(async move {
            loop {
                me.m.lock().match_again = false;
                if let Err(err) = crate::main_process::caught(me.match_all()).await {
                    me.log().error_with("recomp: matching failed", &err);
                }
                let mut m = me.m.lock();
                if !(m.match_again && !me.disposed()) {
                    m.matching = None;
                    break;
                }
            }
            Ok(())
        });
        m.matching = Some(job.clone());
        job
    }

    pub(crate) async fn rematch(&self) {
        let _ = self.rematch_job().await;
    }

    /// Settings › Recompilations › Import (import_run.rs).
    pub(crate) fn importer(&self) -> Arc<RecompImporter> {
        self.importer
            .get_or_init(|| {
                Arc::new(create_recomp_importer(Arc::new(ImporterDeps {
                    inner: self.weak.clone(),
                    log: self.deps.log.clone(),
                })))
            })
            .clone()
    }

    // --- updates --------------------------------------------------------------------------------------------------

    pub(crate) async fn releases_of(
        &self,
        entry: &RecompEntry,
        force: bool,
    ) -> anyhow::Result<Vec<GhRelease>> {
        match &self.deps.fetch_releases {
            Some(fetch) => fetch(entry.clone(), self.http_cache(), force).await,
            None => {
                fetch_releases(
                    entry.host,
                    &entry.repo,
                    &self.http_cache(),
                    FetchReleasesOptions { force: Some(force) },
                )
                .await
            }
        }
    }

    /// Remember whether the version in use is a pre-release and which release is the newest (the Version row).
    pub(crate) fn note_releases(
        &self,
        id: &str,
        tag: &str,
        releases: &[GhRelease],
        hint: &AssetHint,
    ) {
        let current = releases.iter().find(|r| same_tag(&r.tag_name, tag));
        let info = RecompRowRelease {
            prerelease: current.is_some_and(|r| r.prerelease),
            latest: newest_release(releases, hint).map(|r| r.tag_name.clone()),
        };
        self.m.lock().release_info.insert(id.to_string(), info);
    }

    pub(crate) async fn check_updates(
        &self,
        force: bool,
    ) -> anyhow::Result<IndexMap<String, String>> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        for rec in m.installed.values() {
            if self.disposed() {
                break;
            }
            let entry = self.entry_or_stub(&rec.id, rec);
            let checked: anyhow::Result<()> = async {
                let releases = self.releases_of(&entry, force).await?;
                // The record as it is now: an install or a version switch may have finished while the releases
                // loaded.
                let st = self.state().await?;
                let Some(now) = st_read(&st).await?.installed.get(&rec.id).cloned() else {
                    return Ok(());
                };
                let hint = hint_of(&entry, Some(&now));
                self.note_releases(&now.id, &now.tag, &releases, &hint);
                // Pinned to an older release (Change version): no update is offered until Back to latest.
                if now.pinned_tag.as_deref().is_some_and(|t| !t.is_empty()) {
                    self.m.lock().updates.shift_remove(&now.id);
                    return Ok(());
                }
                // Imported from another launcher at a version PlayOut could not find: the newest release is
                // offered.
                let unknown = version_unknown(&now);
                let latest = latest_release(
                    &releases,
                    if unknown {
                        None
                    } else {
                        Some(now.tag.as_str())
                    },
                    &hint,
                    LatestReleaseOptions::default(),
                );
                let as_release = installed_release(&now);
                match latest {
                    Some(latest)
                        if unknown
                            || is_newer(&latest.tag_name, &now.tag, &releases)
                            || is_republished(latest, &as_release, &hint)
                            || replaces_side_piece(latest, &as_release, &hint) =>
                    {
                        self.m
                            .lock()
                            .updates
                            .insert(now.id.clone(), latest.tag_name.clone());
                    }
                    _ => {
                        self.m.lock().updates.shift_remove(&now.id);
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = checked {
                self.log().warn(format!(
                    "recomp: update check of {} failed ({})",
                    rec.id,
                    message(&err)
                ));
            }
        }
        let st = self.state().await?;
        let after = st_read(&st).await?;
        let updates = {
            let mut mm = self.m.lock();
            mm.updates.retain(|id, _| after.installed.contains_key(id));
            mm.release_info
                .retain(|id, _| after.installed.contains_key(id));
            mm.updates.clone()
        };
        self.changed(after.installed.keys().cloned().collect());
        Ok(updates)
    }

    pub(crate) async fn auto_update(&self) -> anyhow::Result<()> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let updates = self.m.lock().updates.clone();
        for (id, tag) in &updates {
            let Some(rec) = m.installed.get(id) else {
                continue;
            };
            if rec.auto_update
                && rec.pinned_tag.as_deref().is_none_or(str::is_empty)
                && !self.busy(id)
                && !self.in_use(id)
            {
                self.log()
                    .info(format!("recomp: updating {id} automatically to {tag}"));
                self.enqueue(id, None)?;
            }
        }
        Ok(())
    }

    /// The start-up / daily pass: catalog, update check, automatic updates. The start-up pass may use the cached
    /// catalog; the daily ones revalidate it (the cache is a day old by then, give or take a few seconds).
    pub(crate) async fn cycle(&self, revalidate: bool) {
        if let Err(err) = self.load_now(revalidate).await {
            self.log().warn_with("recomp: catalog load failed", &err);
        }
        if self.disposed() {
            return;
        }
        let checked: anyhow::Result<()> = async {
            let st = self.state().await?;
            if st_read(&st).await?.installed.is_empty() {
                return Ok(());
            }
            self.check_updates(false).await?;
            self.auto_update().await
        }
        .await;
        if let Err(err) = checked {
            self.log().warn_with("recomp: update check failed", &err);
        }
    }
}
