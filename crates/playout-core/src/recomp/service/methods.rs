// service.ts — "the API": the methods behind RecompMethods that are more than a call of one of the other sections.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::api::{AddRecompResult, RecompFolderKind, SaveConflictKeep};
use playout_shared::recomp::{
    is_unscanned_recomp, AddedRecomp, AddedRecompState, GameFileAccepts, GameFileState,
    GameRecomps, InstalledRecomp, RecompAddInput, RecompBrowseEntry, RecompBrowseTitle,
    RecompBrowseView, RecompCatalogStatus, RecompCloudState, RecompEntry, RecompExecutables,
    RecompHost, RecompImportScan, RecompNotSent, RecompProgress, RecompRelease, RecompRepoCheck,
    RecompRow, RecompSaveSource, RecompSettingsView, RecompSource,
};
use playout_shared::translate_vars;
use playout_shared::types::GameRecompInfo;

use crate::i18n::t_main;
use crate::recomp::add_validate::{
    check_recomp_repo as check_repo, FetchReleasesFn as CheckReleasesFn, RepoCheckDeps,
};
use crate::recomp::added::{is_plain_line, one_line, with_added, MAX_GAME_CHARS};
use crate::recomp::cloud::{resolve_conflict, SaveConflictAnswer, SyncDirection};
use crate::recomp::consoles::is_recomp_console;
use crate::recomp::executables::{exe_full_path, is_user_exe, program_of};
use crate::recomp::gamefiles::library_files_for;
use crate::recomp::http_cache::CachedFetchDeps;
use crate::recomp::import::locale_compare;
use crate::recomp::install::{safe_recomp_id, uninstall_recomp as real_uninstall, UninstallDeps};
use crate::recomp::match_::default_preferred;
use crate::recomp::releases::{
    fetch_readme, newest_release, pin_for, replaces_side_piece, to_recomp_release, GhRelease,
};
use crate::recomp::saves::{
    expand_save_paths, expand_save_template, is_safe_save_root, resolve_save_paths,
    to_save_template, usable_save_templates,
};
use crate::recomp::seen::is_new;
use crate::recomp::state::recomp_playout_dir;
use crate::util::paths::{is_inside, normalize_path, resolve};
use crate::util::real_fs::{rm, RmOptions};

use super::catalog_match::installed_release;
use super::{
    detach, dirname, hint_of, is_dir, is_file, message, same_tag, st_read, st_update, stub_entry,
    text, tm, tm_err, version_unknown, ChooseFileFilter, ChooseFileOptions, FetchReleasesFn, Inner,
    RecompGamesAddEntryInput, RecompGamesArt,
};

fn is_set(text: &Option<String>) -> bool {
    text.as_deref().is_some_and(|t| !t.is_empty())
}

/// `/^[a-z]:[\\/]/i`: a full Windows path (anything else is a save template already).
fn is_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// The first `max` UTF-16 units of a text (JS `slice(0, max)`; a pair cut in half is left out whole).
fn js_prefix(text: &str, max: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

/// The service's own releases seam as the repository check calls it: the seam takes a whole entry, the check only knows
/// the host and the repository.
fn check_releases_fn(fetch: FetchReleasesFn) -> CheckReleasesFn {
    fn typed<F>(f: F) -> F
    where
        F: for<'a> Fn(
            RecompHost,
            &'a str,
            &'a CachedFetchDeps,
        ) -> BoxFuture<'a, anyhow::Result<Vec<GhRelease>>>,
    {
        f
    }
    Arc::new(typed(move |host, repo, cache| {
        let entry = stub_entry(&format!("{}:{repo}", host.as_str()), None);
        fetch(entry, cache.clone(), false)
    }))
}

impl Inner {
    pub(crate) async fn get_game_recomps(
        &self,
        game_id: &str,
    ) -> anyhow::Result<Option<GameRecomps>> {
        let game = self.game_of(game_id)?;
        self.ensure_catalog().await;
        let Some(title) = self.title_for_game(&game) else {
            return Ok(None);
        };
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let installed_ids: Vec<String> = m.installed.keys().cloned().collect();
        let preferred = default_preferred(
            &title,
            &installed_ids,
            m.preferred.get(&title.key).map(String::as_str),
        );
        let mut entries: Vec<RecompEntry> = Vec::new();
        let mut installed: IndexMap<String, InstalledRecomp> = IndexMap::new();
        let mut game_files: IndexMap<String, Vec<GameFileState>> = IndexMap::new();
        for id in &title.entries {
            let rec = m.installed.get(id);
            let Some(entry) = self.effective_entry(id, rec).await else {
                continue;
            };
            if let Some(rec) = rec {
                installed.insert(id.clone(), rec.clone());
            }
            let states = self.states_for(&entry, rec, Some(&game)).await;
            game_files.insert(id.clone(), states);
            entries.push(entry);
        }
        let updates: IndexMap<String, String> = {
            let mm = self.m.lock();
            title
                .entries
                .iter()
                .filter(|id| {
                    !m.installed
                        .get(id.as_str())
                        .is_some_and(|r| is_set(&r.pinned_tag))
                })
                .filter_map(|id| Some((id.clone(), mm.updates.get(id)?.clone())))
                .collect()
        };
        let mut order = vec![preferred.clone()];
        order.extend(title.entries.iter().filter(|id| **id != preferred).cloned());
        let original_image = self.original_image_of(&game, &m, &order, &game_files).await;
        Ok(Some(GameRecomps {
            game_id: game_id.to_string(),
            library_files: library_files_for(&game),
            title,
            entries,
            installed,
            preferred,
            updates,
            game_files,
            original_image,
        }))
    }

    pub(crate) async fn set_preferred_recomp(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> anyhow::Result<()> {
        let game = self.game_of(game_id)?;
        self.ensure_catalog().await;
        let title = self
            .title_for_game(&game)
            .filter(|t| t.entries.iter().any(|e| e == recomp_id))
            .ok_or_else(|| tm_err("mainRecomp.image.notThisGame"))?;
        let st = self.state().await?;
        st_update(&st, |m| {
            m.preferred.insert(title.key.clone(), recomp_id.to_string());
        })
        .await?;
        self.rematch().await;
        self.changed(vec![recomp_id.to_string()]);
        Ok(())
    }

    pub(crate) async fn install_recomp(
        &self,
        recomp_id: &str,
        tag: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ensure_catalog().await;
        let rec = self.installed_of(recomp_id).await?;
        if self.entry_of(recomp_id, rec.as_ref()).is_none() {
            return Err(tm_err("mainRecomp.notInCatalog"));
        }
        self.enqueue(recomp_id, tag)
    }

    /// Refuses while the recompilation is installing or in use (its folder must not change now).
    fn refuse_when_used(&self, recomp_id: &str) -> anyhow::Result<()> {
        if self.busy(recomp_id) {
            return Err(tm_err("mainRecomp.version.installing"));
        }
        if self.in_use(recomp_id) {
            return Err(tm_err("mainRecomp.version.running"));
        }
        Ok(())
    }

    pub(crate) async fn set_recomp_version(
        &self,
        recomp_id: &str,
        tag: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ensure_catalog().await;
        let rec = self.require_installed(recomp_id).await?;
        self.refuse_when_used(recomp_id)?;
        let entry = self
            .entry_of(recomp_id, Some(&rec))
            .ok_or_else(|| tm_err("mainRecomp.notInCatalog"))?;
        // Back to latest: the newest release, and the pin goes (run_install).
        let Some(tag) = tag else {
            return self.enqueue(recomp_id, None);
        };
        let releases = self.releases_of(&entry, false).await?;
        let hint = hint_of(&entry, Some(&rec));
        let Some(release) = releases
            .iter()
            .find(|r| !r.draft && same_tag(&r.tag_name, tag))
        else {
            return Err(anyhow!(t_main(
                "mainRecomp.version.notRelease",
                Some(&translate_vars! { "tag" => tag, "name" => &entry.name }),
            )));
        };
        if to_recomp_release(release, &hint).asset.is_none() {
            return Err(anyhow!(t_main(
                "mainRecomp.version.noWindows",
                Some(&translate_vars! { "tag" => &release.tag_name, "name" => &entry.name }),
            )));
        }
        self.refuse_when_used(recomp_id)?;
        // Already in use: only whether it is kept changes (unless what is installed is a side piece of the game, its
        // server or an editor: then the game is installed at that release).
        if same_tag(&release.tag_name, &rec.tag)
            && !replaces_side_piece(release, &installed_release(&rec), &hint)
        {
            let pin = pin_for(&releases, &release.tag_name, &hint);
            let pinned = is_set(&pin);
            let st = self.state().await?;
            st_update(&st, |m| {
                if let Some(r) = m.installed.get_mut(recomp_id) {
                    r.pinned_tag = pin;
                }
            })
            .await?;
            if pinned {
                self.m.lock().updates.shift_remove(recomp_id);
            }
            self.note_releases(recomp_id, &rec.tag, &releases, &hint);
            self.changed(vec![recomp_id.to_string()]);
            return Ok(());
        }
        self.enqueue(recomp_id, Some(&release.tag_name))
    }

    pub(crate) async fn update_all_recomps(&self) -> anyhow::Result<()> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let ids: Vec<String> = self.m.lock().updates.keys().cloned().collect();
        // An import of an unknown version is offered the newest release on its own (it may be that release already):
        // never all of them downloaded again at once.
        for id in ids {
            let wanted = m
                .installed
                .get(&id)
                .is_some_and(|r| !is_set(&r.pinned_tag) && !version_unknown(r));
            if wanted && !self.busy(&id) && !self.in_use(&id) {
                self.enqueue(&id, None)?;
            }
        }
        Ok(())
    }

    /// The uninstall itself (the folder, its half-done update and its cached download).
    async fn uninstall_files(&self, rec: &InstalledRecomp) -> anyhow::Result<()> {
        let root = self.root().await?;
        let deps = UninstallDeps {
            cache_dir: recomp_playout_dir(&root).join("cache"),
            root,
            log: self.deps.log.clone(),
            now: Some(self.now_fn()),
            cleanup_timeout_ms: None,
        };
        match &self.deps.uninstall {
            Some(uninstall) => uninstall(rec.clone(), deps).await,
            None => real_uninstall(rec, deps).await,
        }
    }

    /// Forget an uninstalled recompilation: its record, and what this session knew of it.
    async fn forget_installed(&self, recomp_id: &str) -> anyhow::Result<()> {
        let st = self.state().await?;
        st_update(&st, |m| {
            m.installed.shift_remove(recomp_id);
        })
        .await?;
        let mut mm = self.m.lock();
        mm.updates.shift_remove(recomp_id);
        mm.release_info.remove(recomp_id);
        mm.progress.shift_remove(recomp_id);
        Ok(())
    }

    pub(crate) async fn uninstall_recomp(&self, recomp_id: &str) -> anyhow::Result<()> {
        let rec = self.require_installed(recomp_id).await?;
        self.refuse_when_used(recomp_id)?;
        self.uninstall_files(&rec).await?;
        self.forget_installed(recomp_id).await?;
        self.rematch().await;
        self.changed(vec![recomp_id.to_string()]);
        Ok(())
    }

    pub(crate) async fn get_recomp_releases(
        &self,
        recomp_id: &str,
    ) -> anyhow::Result<Vec<RecompRelease>> {
        self.ensure_catalog().await;
        let rec = self.installed_of(recomp_id).await?;
        let entry = self
            .entry_of(recomp_id, rec.as_ref())
            .ok_or_else(|| tm_err("mainRecomp.notInCatalog"))?;
        let releases = self.releases_of(&entry, false).await?;
        let hint = hint_of(&entry, rec.as_ref());
        // The newest and the pin follow the rules of the update check and set_recomp_version, so the screens label
        // and warn as main acts.
        let newest = newest_release(&releases, &hint).map(|r| r.tag_name.clone());
        Ok(releases
            .iter()
            .filter(|r| !r.draft)
            .map(|r| {
                let mut out = to_recomp_release(r, &hint);
                out.newest = Some(newest.as_deref().is_some_and(|n| same_tag(n, &r.tag_name)));
                out.pins =
                    Some(out.asset.is_some() && pin_for(&releases, &r.tag_name, &hint).is_some());
                out
            })
            .collect())
    }

    pub(crate) async fn get_recomp_readme(&self, recomp_id: &str) -> anyhow::Result<String> {
        self.ensure_catalog().await;
        let rec = self.installed_of(recomp_id).await?;
        let Some(entry) = self.entry_of(recomp_id, rec.as_ref()) else {
            return Ok(String::new());
        };
        match &self.deps.fetch_readme {
            Some(fetch) => fetch(entry, self.http_cache()).await,
            None => Ok(fetch_readme(entry.host, &entry.repo, &self.http_cache()).await),
        }
    }

    pub(crate) async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> anyhow::Result<Vec<GameFileState>> {
        let game = self.game_of(game_id)?;
        let rec = self
            .installed_of(recomp_id)
            .await?
            .ok_or_else(|| tm_err("mainRecomp.files.installFirst"))?;
        let entry = self
            .effective_entry(recomp_id, Some(&rec))
            .await
            .unwrap_or_else(|| self.entry_or_stub(recomp_id, &rec));
        let need = entry
            .needs
            .iter()
            .find(|n| n.id == need_id)
            .ok_or_else(|| anyhow!("Unknown game file"))?;
        let title = format!("Choose {}", need.label);
        let path = if need.accepts == GameFileAccepts::Folder {
            self.deps.dialog.choose_folder(&title).await
        } else {
            let filters = (!need.formats.is_empty()).then(|| {
                vec![
                    ChooseFileFilter {
                        name: need.label.clone(),
                        extensions: need
                            .formats
                            .iter()
                            .map(|f| f.strip_prefix('.').unwrap_or(f).to_string())
                            .collect(),
                    },
                    ChooseFileFilter {
                        name: tm("mainRecomp.dialog.allFiles"),
                        extensions: vec!["*".to_string()],
                    },
                ]
            });
            self.deps
                .dialog
                .choose_file(ChooseFileOptions {
                    title,
                    filters,
                    default_path: None,
                })
                .await
        };
        match path.filter(|p| !p.as_os_str().is_empty()) {
            None => Ok(self.states_for(&entry, Some(&rec), Some(&game)).await),
            Some(path) => {
                self.set_game_file(game_id, recomp_id, need_id, Some(&text(path)))
                    .await
            }
        }
    }

    pub(crate) async fn pick_recomp_executable(
        &self,
        recomp_id: &str,
    ) -> anyhow::Result<RecompExecutables> {
        let rec = self.require_installed(recomp_id).await?;
        if self.busy(recomp_id) {
            return Err(tm_err("mainRecomp.version.installing"));
        }
        let entry = self.entry_or_stub(recomp_id, &rec);
        let current = self.executables_of(recomp_id).await?.current_full;
        let path = self
            .deps
            .dialog
            .choose_file(ChooseFileOptions {
                title: t_main(
                    "mainRecomp.dialog.chooseProgram",
                    Some(&translate_vars! { "name" => &entry.name }),
                ),
                filters: Some(vec![ChooseFileFilter {
                    name: tm("mainRecomp.dialog.programs"),
                    extensions: vec!["exe".to_string()],
                }]),
                default_path: Some(match current.filter(|c| !c.is_empty()) {
                    Some(current) => dirname(&current),
                    None => rec.dir.clone(),
                }),
            })
            .await;
        match path.filter(|p| !p.as_os_str().is_empty()) {
            None => self.executables_of(recomp_id).await,
            Some(path) => self.set_executable(recomp_id, Some(&text(path))).await,
        }
    }

    pub(crate) async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> anyhow::Result<Option<RecompImportScan>> {
        self.ensure_catalog().await;
        let picked: Vec<String> = match paths {
            Some(paths) => paths.to_vec(),
            None => self
                .deps
                .dialog
                .choose_folders(&tm("mainRecomp.import.chooseFolders"))
                .await
                .into_iter()
                .map(text)
                .collect(),
        };
        if picked.is_empty() {
            return Ok(None);
        }
        self.importer().scan(&picked).await.map(Some)
    }

    pub(crate) async fn get_recomp_settings(&self) -> anyhow::Result<RecompSettingsView> {
        self.ensure_catalog().await;
        self.load_seen().await;
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let mut rows: Vec<RecompRow> = Vec::new();
        // The copy folders are read once (with a time limit) for every row, not once per recompilation.
        let names = self.copy_folder_names().await;
        for rec in m.installed.values() {
            rows.push(self.row_of(rec, &m, Some(names.as_deref())).await?);
        }
        rows.sort_by(|a, b| locale_compare(&a.entry.name, &b.entry.name));
        let progress: Vec<RecompProgress> = self.m.lock().progress.values().cloned().collect();
        Ok(RecompSettingsView {
            catalog: self.catalog_status(),
            root: text(self.root().await?),
            saves_dir: text(self.saves_root()),
            rows,
            busy: progress.into_iter().filter(|p| self.busy(&p.id)).collect(),
        })
    }

    pub(crate) async fn browse_recomps(&self) -> anyhow::Result<RecompBrowseView> {
        self.ensure_catalog().await;
        self.load_added().await;
        self.load_seen().await;
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let at = self.now();
        let (catalog, seen, added) = {
            let mm = self.m.lock();
            (mm.catalog.clone(), mm.seen.clone(), mm.added.clone())
        };
        let added_by_id: HashMap<&str, &AddedRecomp> =
            added.iter().map(|a| (a.id.as_str(), a)).collect();
        // The library is read once here: per recompilation it was read (and copied) twice, which made every heart or
        // install in the browser stall on a large library.
        let all_games = self.deps.library.games();
        let card_of = Inner::added_cards(&all_games);
        let mut games_of: HashMap<&str, Vec<String>> = HashMap::new();
        for g in all_games.iter().filter(|g| g.remote.is_none()) {
            let key = g.metadata.recomp.as_ref().map(|r| r.title_key.as_str());
            if let Some(key) = key.filter(|k| !k.is_empty()) {
                games_of.entry(key).or_default().push(g.id.clone());
            }
        }
        let favorites: HashSet<&str> = m.favorites.iter().map(String::as_str).collect();
        let mut titles: Vec<RecompBrowseTitle> = Vec::new();
        let mut new_count: u32 = 0;
        for (catalog, t) in catalog
            .iter()
            .flat_map(|c| c.titles.values().map(move |t| (c, t)))
        {
            let mut entries: Vec<RecompBrowseEntry> = Vec::new();
            let mut cover: Option<String> = None;
            for id in &t.entries {
                let Some(e) = catalog.entries.get(id) else {
                    continue;
                };
                if cover.is_none() {
                    cover = e.cover_url.clone();
                }
                let mine = if e.sources.contains(&RecompSource::User) {
                    added_by_id.get(id.as_str()).copied()
                } else {
                    None
                };
                let fresh = mine.is_none() && is_new(seen.as_ref(), id, at);
                if fresh {
                    new_count += 1;
                }
                let refused = mine
                    .filter(|a| a.state == AddedRecompState::Local)
                    .and_then(|a| a.refused.clone())
                    .filter(|r| !r.is_empty());
                let card = card_of.get(id);
                entries.push(RecompBrowseEntry {
                    id: id.clone(),
                    name: e.name.clone(),
                    repo: e.repo.clone(),
                    game: e.game.clone(),
                    author: e.author.clone(),
                    blurb: e.blurb.clone(),
                    tags: e.tags.clone(),
                    stars: e.stars,
                    added_at: e.added_at.clone(),
                    updated_at: e.updated_at.clone(),
                    latest_tag: e.latest_tag.clone(),
                    download_bytes: e.download_bytes,
                    recommended: e.recommended,
                    archived: e.archived,
                    repo_url: e.repo_url.clone(),
                    installed: m.installed.contains_key(id),
                    is_new: fresh,
                    // Its own card's heart when it has one (a merge or a paired PC can change it there).
                    favorite: card
                        .map(|c| c.favorite)
                        .unwrap_or_else(|| favorites.contains(id.as_str())),
                    library_game_id: card.map(|c| c.id.clone()),
                    added: mine.map(|a| a.state),
                    awaiting: mine.map(|a| {
                        matches!(
                            a.state,
                            AddedRecompState::Queued | AddedRecompState::Suggested
                        )
                    }),
                    not_sent: mine
                        .filter(|a| a.state == AddedRecompState::Local)
                        .map(|_| {
                            if refused.is_some() {
                                RecompNotSent::Refused
                            } else {
                                RecompNotSent::Off
                            }
                        }),
                    refused_reason: refused,
                    unscanned: is_unscanned_recomp(&e.sources).then_some(true),
                });
            }
            if entries.is_empty() {
                continue;
            }
            titles.push(RecompBrowseTitle {
                key: t.key.clone(),
                game: t.game.clone(),
                system_id: t.system_id.clone(),
                console: t.console.clone(),
                cover_url: cover,
                entries,
                game_ids: games_of.get(t.key.as_str()).cloned().unwrap_or_default(),
            });
        }
        Ok(RecompBrowseView {
            catalog: self.catalog_status(),
            titles,
            new_count,
        })
    }

    pub(crate) async fn set_recomp_favorite(
        &self,
        recomp_id: &str,
        favorite: bool,
    ) -> anyhow::Result<()> {
        let st = self.state().await?;
        st_update(&st, |mm| {
            mm.favorites.retain(|id| id != recomp_id);
            if favorite {
                mm.favorites.push(recomp_id.to_string());
            }
        })
        .await?;
        // Its own library card, when it has one, shows it too.
        if let Some(card) = self.added_card_of(recomp_id) {
            if card.favorite != favorite {
                if let Some(cards) = &self.deps.recomp_games {
                    cards.set_favorite(&card.id, favorite);
                }
            }
        }
        self.changed(vec![recomp_id.to_string()]);
        Ok(())
    }

    pub(crate) async fn add_recomp_to_library(&self, recomp_id: &str) -> anyhow::Result<String> {
        self.ensure_catalog().await;
        if let Some(existing) = self.added_card_of(recomp_id) {
            return Ok(existing.id);
        }
        let cards = self
            .deps
            .recomp_games
            .clone()
            .filter(|c| c.supports_add_entry())
            .ok_or_else(|| tm_err("mainRecomp.cards.cannotAdd"))?;
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let rec = m.installed.get(recomp_id);
        let entry = self
            .entry_of(recomp_id, rec)
            .ok_or_else(|| tm_err("mainRecomp.cards.notInCatalogs"))?;
        let title_key = self
            .title_key_of(recomp_id)
            .unwrap_or_else(|| format!("{}:{}", entry.system_id, entry.game.to_lowercase()));
        let game_id = cards.add_entry(RecompGamesAddEntryInput {
            recomp_id: recomp_id.to_string(),
            title: entry.name,
            platform_id: if entry.system_id.is_empty() || entry.system_id == "other" {
                "pc".to_string()
            } else {
                entry.system_id
            },
            recomp: GameRecompInfo {
                title_key,
                count: 1,
                installed: rec.map(|_| recomp_id.to_string()).into_iter().collect(),
                preferred: recomp_id.to_string(),
                achievements: None,
                updated_at: self.now_iso(),
            },
            favorite: m.favorites.iter().any(|f| f == recomp_id),
            description: if entry.description.is_empty() {
                entry.blurb
            } else {
                entry.description
            },
            developer: entry.author,
            art: RecompGamesArt {
                cover: entry.cover_url,
                hero: entry.hero_url,
                icon: entry.icon_url,
            },
        });
        self.log().info(format!(
            "recomp: {recomp_id} was added to the library as {game_id}"
        ));
        drop(self.rematch_job());
        self.changed(vec![recomp_id.to_string()]);
        Ok(game_id)
    }

    pub(crate) async fn read_recomp_clipboard(&self) -> String {
        let text = match &self.deps.clipboard_text {
            Some(read) => read().await,
            None => String::new(),
        };
        let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        js_prefix(trimmed, 2048)
    }

    pub(crate) async fn check_recomp_repo(&self, url: &str) -> anyhow::Result<RecompRepoCheck> {
        self.ensure_catalog().await;
        self.load_added().await;
        let fetch_releases = self.deps.fetch_releases.clone().map(check_releases_fn);
        let (catalog, added) = {
            let m = self.m.lock();
            (m.catalog.clone(), m.added.clone())
        };
        let deps = RepoCheckDeps {
            cache: self.http_cache(),
            fetch: self.deps.fetch.clone(),
            fetch_releases,
            listed: Arc::new(move |id: &str| {
                catalog
                    .as_ref()
                    .and_then(|c| c.by_repo.get(id)?.first().cloned())
                    .or_else(|| added.iter().any(|a| a.id == id).then(|| id.to_string()))
            }),
            now: None,
        };
        let result = check_repo(url, &deps).await;
        if let RecompRepoCheck::Ok(ok) = &result {
            self.m.lock().checks.insert(ok.id.clone(), ok.clone());
        }
        Ok(result)
    }

    pub(crate) async fn add_recomp(
        &self,
        input: RecompAddInput,
    ) -> anyhow::Result<AddRecompResult> {
        self.ensure_catalog().await;
        self.load_added().await;
        let check = self
            .m
            .lock()
            .checks
            .get(&input.id)
            .cloned()
            .ok_or_else(|| tm_err("mainRecomp.add.checkFirst"))?;
        let game = one_line(&input.game, MAX_GAME_CHARS);
        if game.is_empty() {
            return Err(tm_err("mainRecomp.add.gameMissing"));
        }
        // The metadata repository's check (and every PlayOut) refuses HTML and script URLs: never stored or sent.
        if !is_plain_line(&game) {
            return Err(tm_err("mainRecomp.add.gameNotPlain"));
        }
        if !is_recomp_console(&input.system_id) {
            return Err(tm_err("mainRecomp.add.consoleUnknown"));
        }
        let (listed, added) = {
            let m = self.m.lock();
            (
                m.catalog
                    .as_ref()
                    .is_some_and(|c| c.by_repo.contains_key(&check.id))
                    || m.added.iter().any(|a| a.id == check.id),
                m.added.clone(),
            )
        };
        if listed {
            return Err(anyhow!(t_main(
                "mainRecomp.add.alreadyListed",
                Some(&translate_vars! { "repo" => &check.repo }),
            )));
        }
        let sending = self.deps.cloud.as_ref().is_some_and(|c| c.sends_recomps());
        let entry = AddedRecomp {
            id: check.id.clone(),
            repo: check.repo.clone(),
            game: game.clone(),
            system_id: input.system_id.clone(),
            // The repository's description, as one plain line (text a check would refuse is left out, not sent).
            blurb: Some(check.description.clone()).filter(|d| !d.is_empty() && is_plain_line(d)),
            stars: check.stars,
            license: check.license.clone(),
            archived: check.archived.then_some(true),
            fork: check.fork.then_some(true),
            added_at: self.now_iso(),
            state: if sending {
                AddedRecompState::Queued
            } else {
                AddedRecompState::Local
            },
            pr_url: None,
            refused: None,
        };
        self.save_added(with_added(&added, entry.clone())).await?;
        self.m.lock().checks.remove(&check.id);
        self.log().info(format!(
            "recomp: {} was added ({game}, {})",
            check.repo, input.system_id
        ));
        self.rematch().await;
        self.changed(vec![entry.id.clone()]);
        let result = AddRecompResult {
            id: entry.id.clone(),
            title_key: self.title_key_of(&entry.id).unwrap_or_default(),
        };
        // Sent only while the cloud sends adds; one made while sending is off goes once it is switched on
        // (send_waiting).
        if sending {
            self.send_added(entry);
        }
        Ok(result)
    }

    pub(crate) async fn remove_added_recomp(
        &self,
        recomp_id: &str,
        uninstall_too: bool,
    ) -> anyhow::Result<()> {
        self.load_added().await;
        let entry = self
            .m
            .lock()
            .added
            .iter()
            .find(|a| a.id == recomp_id)
            .cloned()
            .ok_or_else(|| tm_err("mainRecomp.add.notAdded"))?;
        // Its folder found again first when it was moved (as Uninstall does), so the right folder goes.
        let rec = if uninstall_too {
            self.require_installed(recomp_id).await.ok()
        } else {
            None
        };
        if let Some(rec) = rec {
            self.refuse_when_used(recomp_id)?;
            let root = self.root().await?;
            let dir = resolve(&rec.dir);
            if !is_inside(&root, &dir) || normalize_path(&dir) == normalize_path(resolve(&root)) {
                return Err(anyhow!(t_main(
                    "mainRecomp.install.outsideFolder",
                    Some(&translate_vars! { "folder" => text(&dir) }),
                )));
            }
            if let Some(trash) = &self.deps.trash {
                // To the Recycle Bin (never deleted for good); a folder already gone is fine.
                if tokio::fs::metadata(&dir).await.is_ok() {
                    trash(&dir).await?;
                }
                self.log().info(format!(
                    "recomp: {recomp_id} was moved to the Recycle Bin from {}",
                    text(&dir)
                ));
                // What Uninstall removes besides the folder: a half-done update and the cached download.
                let options = RmOptions {
                    recursive: true,
                    force: true,
                    max_retries: 3,
                    // Node's default.
                    retry_delay: 100,
                };
                let _ = rm(format!("{}.staging", text(&dir)), options).await;
                let downloads = recomp_playout_dir(&root).join("cache").join("downloads");
                let _ = rm(downloads.join(safe_recomp_id(recomp_id)), options).await;
            } else {
                self.uninstall_files(&rec).await?;
            }
            self.forget_installed(recomp_id).await?;
        }
        if let Some(cloud) = &self.deps.cloud {
            cloud.withdraw_recomp(recomp_id);
        }
        let mut left = self.m.lock().added.clone();
        left.retain(|a| a.id != recomp_id);
        self.save_added(left).await?;
        self.log().info(format!(
            "recomp: {} was removed from the browser",
            entry.repo
        ));
        self.rematch().await;
        self.changed(vec![recomp_id.to_string()]);
        Ok(())
    }

    pub(crate) async fn refresh_recomp_catalog(&self) -> anyhow::Result<RecompCatalogStatus> {
        if let Err(err) = self.load_now(true).await {
            self.log().warn_with("recomp: catalog refresh failed", &err);
            if self.m.lock().base_catalog.is_none() {
                return Err(anyhow!(err));
            }
        }
        self.changed(Vec::new());
        Ok(self.catalog_status())
    }

    pub(crate) async fn set_recomp_auto_update(
        &self,
        recomp_id: &str,
        on: bool,
    ) -> anyhow::Result<()> {
        self.require_installed(recomp_id).await?;
        let st = self.state().await?;
        st_update(&st, |m| {
            if let Some(r) = m.installed.get_mut(recomp_id) {
                r.auto_update = on;
            }
        })
        .await?;
        self.changed(vec![recomp_id.to_string()]);
        Ok(())
    }

    pub(crate) async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> anyhow::Result<Vec<String>> {
        let rec = self.require_installed(recomp_id).await?;
        let entry = self.entry_or_stub(recomp_id, &rec);
        let ctx = self.save_ctx(&rec);
        let (templates, source): (Vec<String>, Option<RecompSaveSource>) = match paths {
            None => {
                // Detect again: the developer's / catalog's folders, else detection around the next play.
                let blank = InstalledRecomp {
                    save_paths: Vec::new(),
                    save_source: None,
                    ..rec
                };
                let found = resolve_save_paths(&entry, &blank, &ctx).await;
                let source = found.source.filter(|_| !found.paths.is_empty());
                (found.paths, source)
            }
            Some(paths) => {
                let as_templates: Vec<String> = paths
                    .iter()
                    .map(|p| {
                        if is_drive_path(p) {
                            to_save_template(resolve(p), &ctx)
                        } else {
                            p.clone()
                        }
                    })
                    .collect();
                let templates = usable_save_templates(&as_templates, &ctx);
                if templates.len() < as_templates.iter().collect::<HashSet<_>>().len() {
                    self.log().info(format!(
                        "recomp: {recomp_id}: some save folders were left out (unsafe or not usable here)"
                    ));
                }
                (templates, Some(RecompSaveSource::User))
            }
        };
        let resolved = expand_save_paths(&templates, &ctx);
        let st = self.state().await?;
        st_update(&st, |m| {
            let Some(r) = m.installed.get_mut(recomp_id) else {
                return;
            };
            r.save_paths = templates;
            r.save_source = source;
            // A suggestion now in use is no longer suggested.
            if let Some(suggestions) = &mut r.save_suggestions {
                let used: Vec<String> = resolved.iter().map(normalize_path).collect();
                suggestions.retain(|t| {
                    expand_save_template(t, &ctx)
                        .is_some_and(|real| !used.contains(&normalize_path(real)))
                });
            }
        })
        .await?;
        self.changed(vec![recomp_id.to_string()]);
        Ok(resolved.iter().map(text).collect())
    }

    pub(crate) async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let rec = self.require_installed(recomp_id).await?;
        let picked: Option<PathBuf> = match path {
            Some(path) => Some(PathBuf::from(path)),
            None => {
                self.deps
                    .dialog
                    .choose_folder(&tm("mainRecomp.saves.chooseFolder"))
                    .await
            }
        };
        let entry = self.entry_or_stub(recomp_id, &rec);
        let ctx = self.save_ctx(&rec);
        let mut current = resolve_save_paths(&entry, &rec, &ctx).await.paths;
        let Some(picked) = picked.filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(expand_save_paths(&current, &ctx).iter().map(text).collect());
        };
        let real = resolve(picked);
        if !is_safe_save_root(&real, &ctx) {
            return Err(tm_err("mainRecomp.saves.tooBroad"));
        }
        // PlayOut's own folders (the Emulation folder, the Recompilations folder, its data) are refused, and anything
        // holding one; a folder inside this recompilation's own install (a portable recompilation saving next to its
        // program, an install save folder Find offered) is its save folder (is_safe_save_root refuses the install
        // itself). The game's own folder counts too: a setup-program port (Xerenge) installs the game elsewhere, often
        // beside it in the Recompilations folder, and the program chosen under Program is there.
        let own: Vec<PathBuf> = [
            self.emulation_dir(),
            self.root().await?,
            self.deps.user_data.clone(),
        ]
        .into_iter()
        .filter(|d| !d.as_os_str().is_empty())
        .collect();
        let mut game_dirs = vec![resolve(&rec.dir)];
        if is_user_exe(&rec) {
            let full = text(exe_full_path(&rec, rec.exe.as_deref().unwrap_or("")));
            let game_dir = PathBuf::from(dirname(&full));
            // Never a PlayOut folder itself (a program chosen right in the Recompilations folder would open all of
            // it).
            if !own.iter().any(|d| is_inside(&game_dir, d)) {
                game_dirs.push(game_dir);
            }
        }
        let in_own_install = game_dirs
            .iter()
            .any(|d| is_inside(d, &real) && normalize_path(d) != normalize_path(&real));
        let is_play_outs = own.iter().any(|d| is_inside(&real, d))
            || (!in_own_install && own.iter().any(|d| is_inside(d, &real)));
        if is_play_outs {
            return Err(tm_err("mainRecomp.saves.ownFolder"));
        }
        if !is_dir(&real).await {
            return Err(anyhow!(t_main(
                "mainRecomp.saves.notFolder",
                Some(&translate_vars! { "path" => text(&real) }),
            )));
        }
        current.push(to_save_template(&real, &ctx));
        self.set_recomp_save_paths(recomp_id, Some(&current)).await
    }

    pub(crate) async fn set_recomp_cloud(
        &self,
        recomp_id: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.require_installed(recomp_id).await?;
        let st = self.state().await?;
        st_update(&st, |m| {
            if let Some(r) = m.installed.get_mut(recomp_id) {
                r.cloud.enabled = enabled;
                r.cloud.pending = false;
                r.cloud.error = None;
            }
        })
        .await?;
        self.changed(vec![recomp_id.to_string()]);
        // While it is being played the first sync waits for the one after play (a restore now would hit the game).
        if enabled && !self.in_use(recomp_id) {
            if let Some(me) = self.arc() {
                let id = recomp_id.to_string();
                detach(async move {
                    if let Err(err) = me.sync_now(&id, SyncDirection::Manual).await {
                        me.log().warn(format!(
                            "recomp: first sync of {id} failed ({})",
                            message(&err)
                        ));
                    }
                    me.changed(vec![id]);
                });
            }
        }
        Ok(())
    }

    pub(crate) async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> anyhow::Result<RecompCloudState> {
        let keep = match keep {
            SaveConflictKeep::Local => SaveConflictAnswer::Local,
            SaveConflictKeep::Cloud => SaveConflictAnswer::Cloud,
            SaveConflictKeep::Fresh => SaveConflictAnswer::Fresh,
        };
        let next = self
            .with_lock
            .with_lock(recomp_id, || async {
                if self.in_use(recomp_id) {
                    return Err(tm_err("mainRecomp.saves.runningPick"));
                }
                let st = self.state().await?;
                let root_dir = self.emulation_dir();
                let m = self.manifest_for(&root_dir).await?;
                let Some(rec) = m.installed.get(recomp_id) else {
                    return Err(tm_err("mainRecomp.notInstalled"));
                };
                let copy = self.prepare_copy(recomp_id, rec, &m).await?;
                let saves = self.saves_of(recomp_id, rec, &copy.dir).await?;
                let deps = self
                    .copy_deps(&saves.templates, &copy.dir, &root_dir)
                    .await?;
                let result =
                    resolve_conflict(recomp_id, &saves.paths, &rec.cloud, keep, &deps).await?;
                st_update(&st, |mm| {
                    if let Some(r) = mm.installed.get_mut(recomp_id) {
                        r.cloud = result.clone();
                    }
                })
                .await?;
                Ok(result)
            })
            .await?;
        self.changed(vec![recomp_id.to_string()]);
        Ok(next)
    }

    pub(crate) async fn open_recomp_folder(
        &self,
        recomp_id: &str,
        which: RecompFolderKind,
    ) -> anyhow::Result<()> {
        let rec = self.require_installed(recomp_id).await?;
        let open = |path: &Path| (self.deps.open_path)(path);
        match which {
            RecompFolderKind::Install => {
                // The folder of the program Play starts (the user's choice or PlayOut's pick), so it opens where the
                // game is even when the install folder was renamed or the program lives elsewhere; else the install
                // folder.
                let profile_program = self.profile_program(&rec).await;
                let program = program_of(&rec, profile_program.as_deref()).program;
                if let Some(program) = program.filter(|p| !p.is_empty()) {
                    let file = text(exe_full_path(&rec, &program));
                    if is_file(&file).await {
                        return open(Path::new(&dirname(&file))).await;
                    }
                }
                if !is_dir(&rec.dir).await {
                    return Err(anyhow!(t_main(
                        "mainRecomp.saves.dirGone",
                        Some(&translate_vars! { "dir" => &rec.dir }),
                    )));
                }
                open(Path::new(&rec.dir)).await
            }
            RecompFolderKind::Copies => {
                // Made when the Emulation folder is there (a chosen folder on a disconnected drive is not made).
                let emulation = self.emulation_dir();
                if !is_dir(&emulation).await {
                    return Err(anyhow!(t_main(
                        "mainRecomp.saves.emulationUnreachable",
                        Some(&translate_vars! { "folder" => text(&emulation) }),
                    )));
                }
                let dir = self.claim_copy_dir(recomp_id, &rec).await?.dir;
                tokio::fs::create_dir_all(&dir).await?;
                open(&dir).await
            }
            RecompFolderKind::Saves => {
                let entry = self.entry_or_stub(recomp_id, &rec);
                let ctx = self.save_ctx(&rec);
                let templates = resolve_save_paths(&entry, &rec, &ctx).await.paths;
                for p in expand_save_paths(&templates, &ctx) {
                    if is_dir(&p).await {
                        return open(&p).await;
                    }
                    if is_file(&p).await {
                        return open(&resolve(p.join(".."))).await;
                    }
                }
                Err(tm_err("mainRecomp.saves.unknownLocation"))
            }
        }
    }
}
