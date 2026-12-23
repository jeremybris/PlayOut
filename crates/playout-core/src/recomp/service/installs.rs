// service.ts — "installs" and "game files".

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::anyhow;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::recomp::{
    GameFileAccepts, GameFileSource, GameFileState, GameFileVerified, InstalledRecomp, RecompEntry,
    RecompGameFileChoice, RecompProgress, RecompProgressPhase, RecompSaveSource,
};
use playout_shared::recomp_play::{recomp_added_id, recomp_only_key};
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent};

use crate::emulator_setup::download::HttpDeps;
use crate::emulator_setup::run::run_process;
use crate::emulator_setup::sevenzip::ensure_seven_zip;
use crate::i18n::t_main;
use crate::recomp::executables::carry_exe_choice;
use crate::recomp::gamefiles::{
    drop_missing_paths, game_file_states, library_files_for, read_developer_profile,
    verify_game_file, VerifyResult,
};
use crate::recomp::install::{install_recomp, InstallDeps};
use crate::recomp::releases::{
    is_republished, latest_release, newest_release, pin_for, replaces_side_piece,
    LatestReleaseOptions,
};
use crate::recomp::saves::resolve_save_paths;
use crate::recomp::state::{default_cloud_state, recomp_playout_dir, RecompManifest};
use crate::util::paths::resolve;

use super::catalog_match::installed_release;
use super::{
    hint_of, message, same_tag, st_read, st_update, text, tm, tm_err, version_unknown, Inner,
    VERIFY_LIMIT_BYTES,
};

impl Inner {
    // --- installs -------------------------------------------------------------------------------------------------

    /// `tag`: that release (Change version, or the Releases list on the Recompilation page). Chosen for an
    /// installed recompilation, a release older than the newest is pinned (run_install).
    ///
    /// PORT-NOTE: TS chained each install on a promise (`queueTail`); here the installs wait in a channel one
    /// task works through, in the order they were asked for.
    pub(crate) fn enqueue(&self, id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        let queued = Inner::base_progress(id);
        {
            // Checked and taken in one step, as the TS did (its check and report had no await in between): of two
            // calls at once only one is queued, and no start gets in between.
            let mut m = self.m.lock();
            let installing = m.progress.get(id).is_some_and(|p| {
                p.phase != RecompProgressPhase::Done && p.phase != RecompProgressPhase::Failed
            });
            if installing || self.importing(id) {
                return Err(tm_err("mainRecomp.alreadyInstalling"));
            }
            if m.playing.contains_key(id) || m.launching.contains(id) {
                return Err(tm_err("mainRecomp.runningCloseFirst"));
            }
            m.progress.insert(id.to_string(), queued.clone());
        }
        self.deps.events.emit(PlayOutEvent::RecompProgress(queued));
        let job = (id.to_string(), tag.map(str::to_string));
        let mut m = self.m.lock();
        let waiting = match &m.queue_tx {
            Some(tx) => tx.send(job).err().map(|e| e.0),
            None => Some(job),
        };
        if let Some(job) = waiting {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();
            let weak = self.weak.clone();
            tokio::spawn(async move {
                while let Some((id, tag)) = rx.recv().await {
                    let Some(me) = weak.upgrade() else {
                        break;
                    };
                    me.run_install(&id, tag.as_deref()).await;
                }
            });
            let _ = tx.send(job);
            m.queue_tx = Some(tx);
        }
        Ok(())
    }

    async fn run_install(&self, id: &str, tag: Option<&str>) {
        if self.disposed() {
            return;
        }
        if let Err(err) = crate::main_process::caught(self.run_install_steps(id, tag)).await {
            let last = self.m.lock().progress.get(id).cloned();
            if last.as_ref().map(|p| p.phase) != Some(RecompProgressPhase::Failed) {
                self.report(RecompProgress {
                    phase: RecompProgressPhase::Failed,
                    message: Some(message(&err)),
                    warning: last.and_then(|p| p.warning),
                    ..Inner::base_progress(id)
                });
            }
            self.log().warn(format!(
                "recomp: installing {id} failed ({})",
                message(&err)
            ));
            self.changed(vec![id.to_string()]);
        }
    }

    async fn run_install_steps(&self, id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        let tag = tag.filter(|t| !t.is_empty());
        let st = self.state().await?;
        let r = self.root().await?;
        let previous: Option<InstalledRecomp> = st_read(&st).await?.installed.get(id).cloned();
        let Some(entry) = self.entry_of(id, previous.as_ref()) else {
            return Err(tm_err("mainRecomp.notInCatalog"));
        };
        self.report(RecompProgress {
            phase: RecompProgressPhase::Checking,
            message: Some(tm("mainRecomp.lookingForRelease")),
            ..Inner::base_progress(id)
        });
        let hint = hint_of(&entry, previous.as_ref());
        let releases = self.releases_of(&entry, false).await?;
        let pinned = previous
            .as_ref()
            .is_some_and(|p| p.pinned_tag.as_deref().is_some_and(|t| !t.is_empty()));
        // A tag: that release (Change version, the Releases list). None: the newest — from a pinned version (Back
        // to latest) the project's newest release, else the update latest_release offers.
        let release = match tag {
            Some(tag) => releases.iter().find(|x| same_tag(&x.tag_name, tag)),
            None if pinned => newest_release(&releases, &hint),
            None => latest_release(
                &releases,
                previous
                    .as_ref()
                    .filter(|p| !version_unknown(p))
                    .map(|p| p.tag.as_str()),
                &hint,
                LatestReleaseOptions::default(),
            ),
        };
        let Some(release) = release.cloned() else {
            return Err(anyhow!(match tag {
                Some(tag) => t_main(
                    "mainRecomp.releaseNotFound",
                    Some(&translate_vars! { "tag" => tag, "name" => &entry.name }),
                ),
                None => t_main(
                    "mainRecomp.noWindowsDownload",
                    Some(&translate_vars! { "name" => &entry.name }),
                ),
            }));
        };
        if let Some(prev) = previous.as_ref() {
            let as_release = installed_release(prev);
            if tag.is_none()
                && !version_unknown(prev)
                && same_tag(&release.tag_name, &prev.tag)
                && !is_republished(&release, &as_release, &hint)
                && !replaces_side_piece(&release, &as_release, &hint)
            {
                self.m.lock().updates.shift_remove(id);
                self.note_releases(id, &release.tag_name, &releases, &hint);
                if pinned {
                    st_update(&st, |mm| {
                        if let Some(r) = mm.installed.get_mut(id) {
                            r.pinned_tag = None;
                        }
                    })
                    .await?;
                }
                self.report(RecompProgress {
                    phase: RecompProgressPhase::Done,
                    progress: Some(1.0),
                    message: Some(t_main(
                        "mainRecomp.upToDate",
                        Some(&translate_vars! { "name" => &entry.name }),
                    )),
                    ..Inner::base_progress(id)
                });
                self.changed(vec![id.to_string()]);
                return Ok(());
            }
        }
        let http = HttpDeps {
            fetch: self.deps.fetch.clone(),
            signal: Some(self.controller.clone()),
            ..HttpDeps::new(self.deps.log.clone())
        };
        // The pipeline ends with 'done' before its record is stored here. Reported at once, the recompilation would
        // stop being busy while the stored record is still the one of the release before: a Change version, an
        // uninstall or a start in that moment would act on it, and the page would show the old release as just
        // installed. So that last report waits until the record is stored and the library matched again.
        let finished: Arc<Mutex<Option<RecompProgress>>> = Arc::new(Mutex::new(None));
        let playout_dir = recomp_playout_dir(&r);
        let install_deps = InstallDeps {
            root: r.clone(),
            cache_dir: playout_dir.join("cache"),
            http: http.clone(),
            seven_zip: {
                let dir = playout_dir.clone();
                let http = http.clone();
                Arc::new(move || {
                    let dir = dir.clone();
                    let http = http.clone();
                    async move { ensure_seven_zip(dir, http).await }.boxed()
                })
            },
            run: match &self.deps.run {
                Some(run) => run.clone(),
                None => Arc::new(run_process),
            },
            log: self.deps.log.clone(),
            on_progress: {
                let finished = finished.clone();
                let weak = self.weak.clone();
                Arc::new(move |p: RecompProgress| {
                    if p.phase == RecompProgressPhase::Done {
                        *finished.lock() = Some(p);
                    } else if let Some(me) = weak.upgrade() {
                        me.report(p);
                    }
                })
            },
            now: Some(self.now_fn()),
            free_space: None,
            cleanup_timeout_ms: None,
        };
        let mut record = match &self.deps.install {
            Some(install) => {
                install(
                    entry.clone(),
                    release.clone(),
                    previous.clone(),
                    install_deps,
                )
                .await?
            }
            None => install_recomp(&entry, &release, previous.as_ref(), &install_deps).await?,
        };
        // A release older than the newest chosen for an installed recompilation (Change version in Settings, or the
        // Releases list on the Recompilation page) is kept (pinned); the newest, an update or a first install
        // follows updates again.
        record.pinned_tag = if tag.is_some() && previous.is_some() {
            pin_for(&releases, &release.tag_name, &hint)
        } else {
            None
        };
        if previous.is_none() {
            record.cloud = default_cloud_state();
        }
        let profile = read_developer_profile(&record.dir).await;
        if record.exe.as_deref().is_none_or(str::is_empty) {
            if let Some(program) = profile
                .and_then(|p| p.start)
                .and_then(|s| s.program)
                .filter(|p| !p.is_empty())
            {
                record.exe = Some(program);
            }
        }
        if record.save_source != Some(RecompSaveSource::User) {
            let saves = resolve_save_paths(&entry, &record, &self.save_ctx(&record)).await;
            if !saves.paths.is_empty() {
                record.save_paths = saves.paths;
                record.save_source = saves.source;
            }
        }
        // PORT-NOTE: the update's closure owns a copy of the record (a borrowed one cannot live in the boxed future
        // `update_async` takes); the record as the user's program choice left it comes back through `stored`.
        let stored: Arc<Mutex<Option<InstalledRecomp>>> = Arc::new(Mutex::new(None));
        {
            let stored = stored.clone();
            let mut record = record.clone();
            let previous = previous.clone();
            let log = self.deps.log.clone();
            let id = id.to_string();
            st.update_async(move |mm: &mut RecompManifest| {
                async move {
                    let current = mm.installed.get(&id).cloned();
                    // The program the user chose stays while its file is there (else PlayOut's new pick, logged).
                    carry_exe_choice(&mut record, current.as_ref().or(previous.as_ref()), &log)
                        .await;
                    let Some(current) = current else {
                        if previous.is_none() {
                            record.cloud = default_cloud_state();
                        }
                        *stored.lock() = Some(record.clone());
                        mm.installed.insert(id, record);
                        return Ok(());
                    };
                    *stored.lock() = Some(record.clone());
                    // The download took a while: the user's settings and the cloud sync state stored meanwhile win
                    // over the copy taken before it. Only what the install itself knows comes from `record`.
                    let saves_kept = current.save_source == Some(RecompSaveSource::User)
                        || match &previous {
                            None => true,
                            Some(previous) => {
                                current.save_source != previous.save_source
                                    || current.save_paths.join("\n")
                                        != previous.save_paths.join("\n")
                            }
                        };
                    let mut merged = record;
                    merged.installed_at = current.installed_at;
                    merged.auto_update = current.auto_update;
                    merged.game_files = current.game_files;
                    merged.cloud = current.cloud;
                    if current.save_suggestions.is_some() {
                        merged.save_suggestions = current.save_suggestions;
                    }
                    if current
                        .save_copy_folder
                        .as_deref()
                        .is_some_and(|f| !f.is_empty())
                    {
                        merged.save_copy_folder = current.save_copy_folder;
                    }
                    if current.old_copy_adopted == Some(true) {
                        merged.old_copy_adopted = Some(true);
                    }
                    // The start count and the player's confirmation of the program (image_offer.rs) survive an
                    // update: count_start starts again by itself when the program changed.
                    if current.exe_identified.is_some() {
                        merged.exe_identified = current.exe_identified;
                    }
                    if saves_kept {
                        merged.save_paths = current.save_paths;
                        merged.save_source = current.save_source;
                    }
                    mm.installed.insert(id, merged);
                    Ok(())
                }
                .boxed()
            })
            .await?;
        }
        if let Some(carried) = stored.lock().take() {
            record = carried;
        }
        self.m.lock().updates.shift_remove(id);
        self.note_releases(id, &record.tag, &releases, &hint);
        self.log().info(format!(
            "recomp: {id} {} at {} in {}{}",
            if previous.is_some() {
                "updated"
            } else {
                "installed"
            },
            record.tag,
            record.dir,
            if record.pinned_tag.as_deref().is_some_and(|t| !t.is_empty()) {
                " (pinned)"
            } else {
                ""
            }
        ));
        // Nobody documents the saves: look in the usual places now (the first play detects them otherwise).
        if previous.is_none() {
            if let Err(err) = self.find_saves(id).await {
                self.log().warn(format!(
                    "recomp: looking for the saves of {id} failed ({})",
                    message(&err)
                ));
            }
        }
        self.rematch().await;
        let last = finished.lock().take();
        self.report(last.unwrap_or_else(|| RecompProgress {
            phase: RecompProgressPhase::Done,
            progress: Some(1.0),
            ..Inner::base_progress(id)
        }));
        self.changed(vec![id.to_string()]);
        Ok(())
    }

    // --- game files -----------------------------------------------------------------------------------------------

    async fn verified_for(
        &self,
        entry: &RecompEntry,
        states: &[GameFileState],
    ) -> HashMap<String, VerifyResult> {
        let mut out: HashMap<String, VerifyResult> = HashMap::new();
        for s in states {
            let Some(path) = s.path.as_deref().filter(|p| !p.is_empty()) else {
                continue;
            };
            if out.contains_key(path) || s.need.hashes.is_empty() {
                continue;
            }
            let Ok(st) = tokio::fs::metadata(path).await else {
                continue;
            };
            if !st.is_file() || st.len() > VERIFY_LIMIT_BYTES {
                continue;
            }
            let verified: GameFileVerified = match entry.needs.iter().find(|n| n.id == s.need.id) {
                Some(need) => verify_game_file(path, need, Some(&self.digest_cache)).await,
                None => verify_game_file(path, s, Some(&self.digest_cache)).await,
            };
            out.insert(path.to_string(), verified);
        }
        out
    }

    /// The game-file state of an entry for a game: picks, library files, checks, missing paths dropped.
    pub(crate) async fn states_for(
        &self,
        entry: &RecompEntry,
        installed: Option<&InstalledRecomp>,
        game: Option<&Game>,
    ) -> Vec<GameFileState> {
        let mut lib: Vec<String> = game.map(library_files_for).unwrap_or_default();
        // A recompilation's own card (Add to library, or made because the game was not in the library) has no game
        // file: the library's games of its title lend theirs (the original's disc image, when it is in the
        // library).
        if let Some(game) = game {
            if recomp_added_id(game).is_some() || recomp_only_key(game).is_some() {
                let key = game
                    .metadata
                    .recomp
                    .as_ref()
                    .map(|r| r.title_key.as_str())
                    .filter(|k| !k.is_empty());
                if let Some(key) = key {
                    for other in self.deps.library.games() {
                        if other.id != game.id
                            && other.remote.is_none()
                            && other.metadata.recomp.as_ref().map(|r| r.title_key.as_str())
                                == Some(key)
                        {
                            lib.extend(library_files_for(&other));
                        }
                    }
                }
            }
        }
        let first = game_file_states(entry, installed, &lib, &HashMap::new());
        let verified = self.verified_for(entry, &first).await;
        drop_missing_paths(&game_file_states(entry, installed, &lib, &verified)).await
    }

    pub(crate) async fn set_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<Vec<GameFileState>> {
        let game = self.game_of(game_id)?;
        let Some(rec) = self.installed_of(recomp_id).await? else {
            return Err(tm_err("mainRecomp.files.installFirst"));
        };
        let entry = self
            .effective_entry(recomp_id, Some(&rec))
            .await
            .unwrap_or_else(|| self.entry_or_stub(recomp_id, &rec));
        let Some(need) = entry.needs.iter().find(|n| n.id == need_id) else {
            return Err(anyhow!("Unknown game file"));
        };
        if let Some(path) = path {
            let Ok(st) = tokio::fs::metadata(path).await else {
                return Err(anyhow!(t_main(
                    "mainRecomp.files.notFound",
                    Some(&translate_vars! { "path" => path }),
                )));
            };
            if st.is_dir() && need.accepts == GameFileAccepts::File {
                return Err(tm_err("mainRecomp.files.pickFile"));
            }
            if st.is_file() && need.accepts == GameFileAccepts::Folder {
                return Err(tm_err("mainRecomp.files.pickFolder"));
            }
        }
        let st = self.state().await?;
        let next = st_update(&st, |m| {
            let Some(r) = m.installed.get_mut(recomp_id) else {
                return;
            };
            match path {
                None => {
                    r.game_files.shift_remove(need_id);
                }
                Some(path) => {
                    r.game_files.insert(
                        need_id.to_string(),
                        RecompGameFileChoice {
                            path: text(resolve(path)),
                            source: GameFileSource::Picked,
                        },
                    );
                }
            }
        })
        .await?;
        self.changed(vec![recomp_id.to_string()]);
        if let Err(err) = self.recheck_image_offers(recomp_id).await {
            self.log().warn(format!(
                "recomp: {recomp_id}: could not check its disc image questions ({})",
                message(&err)
            ));
        }
        Ok(self
            .states_for(&entry, next.installed.get(recomp_id), Some(&game))
            .await)
    }
}
