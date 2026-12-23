// service.ts — "views" and "recompilations added in the browser".

use std::collections::HashSet;
use std::path::PathBuf;

use indexmap::IndexMap;
use playout_shared::recomp::{
    AddedRecomp, AddedRecompState, InstalledRecomp, RecompAlternative, RecompCatalogFetchedAt,
    RecompCatalogStatus, RecompRow, RecompRowOriginalImage, RecompSaveSource, RecompSaves,
};

use crate::recomp::saves::{
    expand_save_paths, expand_save_template, find_save_folders, resolve_save_paths,
    to_save_template, usable_save_templates, FindSaveFoldersOptions, SaveContext,
};
use crate::recomp::state::RecompManifest;
use crate::util::paths::is_inside;

use super::{detach, st_read, st_update, text, tm_err, Inner, RecompSubmitInput};

/// Suggested save folders (real paths) that are usable here and not already in use.
fn suggestions_of(rec: &InstalledRecomp, in_use: &[PathBuf], ctx: &SaveContext) -> Vec<String> {
    let suggested = rec.save_suggestions.as_deref().unwrap_or(&[]);
    usable_save_templates(suggested, ctx)
        .iter()
        .filter_map(|t| expand_save_template(t, ctx))
        .filter(|real| {
            !in_use
                .iter()
                .any(|u| is_inside(u, real) || is_inside(real, u))
        })
        .map(text)
        .collect()
}

impl Inner {
    // --- views ----------------------------------------------------------------------------------------------------

    pub(crate) fn catalog_status(&self) -> RecompCatalogStatus {
        let (catalog, refreshing) = {
            let m = self.m.lock();
            (m.catalog.clone(), m.refreshing)
        };
        let matched_games = self
            .deps
            .library
            .games()
            .iter()
            .filter(|g| g.metadata.recomp.is_some() && g.remote.is_none())
            .count() as u32;
        let catalog = catalog.as_deref();
        RecompCatalogStatus {
            fetched_at: catalog
                .map(|c| c.fetched_at.clone())
                .unwrap_or(RecompCatalogFetchedAt {
                    decomp_buddy: None,
                    recomplauncher: None,
                }),
            entries: catalog.map_or(0, |c| c.entries.len() as u32),
            titles: catalog.map_or(0, |c| c.titles.len() as u32),
            matched_games,
            new_entries: Some(self.new_count()),
            offline: catalog.map(|c| c.offline.clone()).unwrap_or_default(),
            refreshing,
        }
    }

    /// One recompilation's saves: folders in use, suggestions, and where the copies live (`names`: the copy folders,
    /// read once for a whole listing, `Some(None)` when they could not be read; `None`: read now).
    pub(crate) async fn saves_view(
        &self,
        id: &str,
        rec: &InstalledRecomp,
        names: Option<Option<&[String]>>,
    ) -> anyhow::Result<RecompSaves> {
        let entry = self.entry_or_stub(id, rec);
        let ctx = self.save_ctx(rec);
        let found = resolve_save_paths(&entry, rec, &ctx).await;
        let resolved = expand_save_paths(&found.paths, &ctx);
        let saves_dir = match names {
            Some(names) => self.copy_dir_with(id, Some(rec), names),
            None => self.copy_dir_of(id, Some(rec)).await,
        };
        Ok(RecompSaves {
            source: if found.paths.is_empty() {
                rec.save_source
            } else {
                found.source
            },
            suggestions: suggestions_of(rec, &resolved, &ctx),
            templates: found.paths,
            resolved: resolved.iter().map(text).collect(),
            saves_dir: text(saves_dir),
            cloud: rec.cloud.clone(),
        })
    }

    /// Look for the save folders in the usual places (find_save_folders). With none known, a single folder found is
    /// used (source 'detected') only when it is a strong match (named like the whole game, project, repository or
    /// program, or a save folder of the install): a folder sharing just a word ("DarkSoulsIII" for Perfect Dark) is
    /// only offered; everything else found and not in use becomes the suggestions. PlayOut's own folders and the other
    /// recompilations' save folders are never offered.
    pub(crate) async fn find_saves(&self, id: &str) -> anyhow::Result<RecompSaves> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let Some(rec) = m.installed.get(id) else {
            return Err(tm_err("mainRecomp.notInstalled"));
        };
        let entry = self.entry_or_stub(id, rec);
        let ctx = self.save_ctx(rec);
        let current = resolve_save_paths(&entry, rec, &ctx).await;
        let in_use = expand_save_paths(&current.paths, &ctx);
        let mut exclude: Vec<PathBuf> = vec![
            self.root().await?,
            self.emulation_dir(),
            self.deps.user_data.clone(),
        ];
        for other in m.installed.values().filter(|other| other.id != id) {
            exclude.push(PathBuf::from(&other.dir));
            exclude.extend(expand_save_paths(&other.save_paths, &self.save_ctx(other)));
        }
        let mut fresh = find_save_folders(
            &entry,
            rec,
            &ctx,
            FindSaveFoldersOptions {
                exclude: Some(exclude),
            },
        )
        .await;
        fresh.retain(|f| {
            !in_use
                .iter()
                .any(|u| is_inside(u, &f.path) || is_inside(&f.path, u))
        });
        let use_one = current.paths.is_empty() && fresh.len() == 1 && fresh[0].strong;
        if !fresh.is_empty() {
            let paths: Vec<String> = fresh.iter().map(|f| text(&f.path)).collect();
            self.log().info(format!(
                "recomp: {id} save folders found: {}{}",
                paths.join(", "),
                if use_one { " (using it)" } else { "" }
            ));
        }
        let templates: Vec<String> = fresh
            .iter()
            .map(|f| to_save_template(&f.path, &ctx))
            .collect();
        let next = st_update(&st, |mm| {
            let Some(r) = mm.installed.get_mut(id) else {
                return;
            };
            if use_one {
                r.save_paths = templates;
                r.save_source = Some(RecompSaveSource::Detected);
                r.save_suggestions = Some(Vec::new());
            } else {
                r.save_suggestions = Some(templates);
            }
        })
        .await?;
        self.changed(vec![id.to_string()]);
        let Some(after) = next.installed.get(id) else {
            return Err(tm_err("mainRecomp.notInstalled"));
        };
        self.saves_view(id, after, None).await
    }

    /// Settings › Recompilations' "Delete…" for recompilation `id`: what of a matched game (`game_ids`, the first with
    /// something) may go, as the game's Recompilation page offers it for this recompilation. Never fails the listing.
    async fn original_image_of_row(
        &self,
        id: &str,
        m: &RecompManifest,
        game_ids: &[String],
    ) -> Option<RecompRowOriginalImage> {
        let order = [id.to_string()];
        for game_id in game_ids {
            let Some(game) = self.deps.library.get_game(game_id) else {
                continue;
            };
            if game.remote.is_some() {
                continue;
            }
            let found = self
                .original_image_of(&game, m, &order, &IndexMap::new())
                .await;
            if let Some(image) = found {
                return Some(RecompRowOriginalImage {
                    image,
                    game_id: game_id.clone(),
                });
            }
        }
        None
    }

    pub(crate) async fn row_of(
        &self,
        rec: &InstalledRecomp,
        m: &RecompManifest,
        names: Option<Option<&[String]>>,
    ) -> anyhow::Result<RecompRow> {
        let entry = self.entry_or_stub(&rec.id, rec);
        let key = self.title_key_of(&rec.id).filter(|k| !k.is_empty());
        let saves = self.saves_view(&rec.id, rec, names).await?;
        let game_ids: Vec<String> = match &key {
            Some(key) => self
                .deps
                .library
                .games()
                .into_iter()
                .filter(|g| {
                    g.remote.is_none()
                        && g.metadata
                            .recomp
                            .as_ref()
                            .is_some_and(|r| r.title_key == *key)
                })
                .map(|g| g.id)
                .collect(),
            None => Vec::new(),
        };
        let original_image = self.original_image_of_row(&rec.id, m, &game_ids).await;
        let catalog = self.catalog();
        let alternatives: Vec<RecompAlternative> = match (&catalog, &key) {
            (Some(catalog), Some(key)) => catalog
                .titles
                .get(key)
                .map(|t| t.entries.as_slice())
                .unwrap_or(&[])
                .iter()
                .filter(|id| **id != rec.id)
                .map(|id| RecompAlternative {
                    id: id.clone(),
                    name: catalog
                        .entries
                        .get(id)
                        .map(|e| e.name.clone())
                        .unwrap_or_else(|| id.clone()),
                    installed: m.installed.contains_key(id),
                })
                .collect(),
            _ => Vec::new(),
        };
        let (update, release) = {
            let mm = self.m.lock();
            let pinned = rec.pinned_tag.as_deref().is_some_and(|t| !t.is_empty());
            (
                if pinned {
                    None
                } else {
                    mm.updates.get(&rec.id).cloned()
                },
                mm.release_info.get(&rec.id).cloned(),
            )
        };
        Ok(RecompRow {
            entry,
            installed: InstalledRecomp {
                save_paths: saves.templates,
                save_source: saves.source,
                ..rec.clone()
            },
            game_ids,
            update,
            release,
            alternatives,
            resolved_save_paths: saves.resolved,
            saves_dir: saves.saves_dir,
            save_suggestions: saves.suggestions,
            original_image,
        })
    }

    // --- recompilations added in the browser ----------------------------------------------------------------------

    /// Note how far an add got (the cloud sent it, or refused it: `refused` says why).
    pub(crate) async fn note_added_state(
        &self,
        id: &str,
        state: AddedRecompState,
        pr_url: Option<&str>,
        refused: Option<&str>,
    ) -> anyhow::Result<()> {
        self.load_added().await;
        let mut added = self.m.lock().added.clone();
        let why = refused
            .filter(|r| state == AddedRecompState::Local && !r.is_empty())
            .map(str::to_string);
        let Some(entry) = added.iter_mut().find(|a| a.id == id) else {
            return Ok(());
        };
        if entry.state == state && entry.pr_url.as_deref() == pr_url && entry.refused == why {
            return Ok(());
        }
        entry.state = state;
        if let Some(pr_url) = pr_url.filter(|u| !u.is_empty()) {
            entry.pr_url = Some(pr_url.to_string());
        }
        entry.refused = why;
        self.save_added(added).await?;
        if state == AddedRecompState::Published {
            self.note_known(vec![id.to_string()]).await;
        }
        self.changed(vec![id.to_string()]);
        Ok(())
    }

    /// Send the adds that wait: 'queued' ones the cloud's queue does not hold, and (while the cloud sends adds)
    /// 'local' ones made while sending was off. One the cloud refused is never sent again.
    pub(crate) fn send_waiting(&self) {
        let Some(cloud) = &self.deps.cloud else {
            return;
        };
        let queued: HashSet<String> = cloud.queued_recomp_ids().into_iter().collect();
        let sends = cloud.sends_recomps();
        let added = self.m.lock().added.clone();
        for a in added {
            if queued.contains(&a.id) {
                continue;
            }
            let refused = a.refused.as_deref().is_some_and(|r| !r.is_empty());
            if a.state == AddedRecompState::Queued
                || (sends && a.state == AddedRecompState::Local && !refused)
            {
                self.send_added(a);
            }
        }
    }

    /// Send an add to the metadata cloud (the owner publishes, anyone else suggests) and note how far it got. Nobody
    /// waits for it (TS: always called as `void sendAdded(..)`).
    pub(crate) fn send_added(&self, entry: AddedRecomp) {
        let (Some(me), Some(cloud)) = (self.arc(), self.deps.cloud.clone()) else {
            return;
        };
        detach(async move {
            let sent: anyhow::Result<()> = async {
                let r = cloud
                    .submit_recomp(RecompSubmitInput {
                        id: entry.id.clone(),
                        repo: entry.repo.clone(),
                        game: entry.game.clone(),
                        system_id: entry.system_id.clone(),
                        blurb: entry.blurb.clone().filter(|b| !b.is_empty()),
                    })
                    .await?;
                // Removed while it was being sent, or a flush sent it meanwhile (and noted it): nothing to note.
                let current =
                    me.m.lock()
                        .added
                        .iter()
                        .find(|a| a.id == entry.id)
                        .map(|a| a.state);
                let (Some(current), Some(state)) = (current, r.state) else {
                    return Ok(());
                };
                // Never back from sent to unsent: a late answer of this call loses to what a flush noted already.
                if matches!(
                    current,
                    AddedRecompState::Suggested | AddedRecompState::Published
                ) && matches!(state, AddedRecompState::Local | AddedRecompState::Queued)
                {
                    return Ok(());
                }
                me.note_added_state(&entry.id, state, r.pr_url.as_deref(), r.refused.as_deref())
                    .await
            }
            .await;
            if let Err(err) = sent {
                me.log()
                    .warn_with(format!("recomp: {} could not be sent", entry.repo), &err);
            }
        });
    }
}
