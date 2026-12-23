// service.ts — "Delete the original disc image?" and "Delete the unpacked game folder" (image_offer.rs).

use std::sync::Arc;

use playout_shared::api::{RecompAnswerResult, RecompImageOfferAnswer};
use playout_shared::recomp::{
    GameFileState, InstalledRecomp, RecompEntry, RecompImageOffer, RecompUnpackedFolder,
};
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent, RecompImageOffersPayload};

use crate::i18n::t_main;
use crate::recomp::executables::{exe_full_path, program_of};
use crate::recomp::game_folder::{setup_game_folder, unpacked_setup_for};
use crate::recomp::image_offer::{
    folder_offer_key, has_disc_image, image_offer_key, image_stays, unpacked_folder_use,
    ImageStays, RecompDiskUse,
};
use crate::recomp::state::{
    RecompImageOfferRecord, RecompImageOfferRecordState, RecompManifest, RecompState,
    RecompUnpackedFolderRecord, RecompUnpackedFolderRecordState,
};
use crate::util::game_title::display_title;
use crate::util::paths::{is_inside, normalize_path};

use super::held::HoldAttempt;
use super::{
    basename, detach, dirname, is_file, is_installer_record, message, st_read, st_update, text, tm,
    ImagePlan, ImagePlanOptions, Inner, UnpackedFolderPlan,
};

/// The folder PlayOut unpacked for a recompilation, as it may go now.
#[derive(Debug, Clone)]
pub(crate) struct FolderOk {
    pub record: RecompUnpackedFolderRecord,
    pub total_bytes: Option<u64>,
}

/// `folder_of`'s answer when PlayOut unpacked a folder: it may go (`Ok`), or `Why` it must stay.
#[derive(Debug, Clone)]
pub(crate) enum FolderCheck {
    Ok(FolderOk),
    Why(String),
}

impl FolderCheck {
    pub(crate) fn ok(self) -> Option<FolderOk> {
        match self {
            FolderCheck::Ok(f) => Some(f),
            FolderCheck::Why(_) => None,
        }
    }
}

/// The image part of a question: its game while it may still be answered with Delete, else why not ("gone").
pub(crate) enum ImagePart {
    Game(Box<Game>),
    Why(String),
}

fn result(ok: bool, message: String) -> RecompAnswerResult {
    RecompAnswerResult { ok, message }
}

fn set_folder_state(mm: &mut RecompManifest, folder: &str, next: RecompUnpackedFolderRecordState) {
    if let Some(r) = mm.unpacked_folders.get_mut(&normalize_path(folder)) {
        // A folder already in the Recycle Bin stays so until a new unpack (Keep it never brings it back).
        if next == RecompUnpackedFolderRecordState::Deleted
            || r.state == RecompUnpackedFolderRecordState::Unpacked
        {
            r.state = next;
        }
    }
}

/// A question offering `folder` is waiting already (with or without an image).
fn folder_asked(m: &RecompManifest, folder: &str) -> bool {
    m.image_offers.values().any(|o| {
        o.state == RecompImageOfferRecordState::Pending
            && o.folder
                .as_deref()
                .is_some_and(|f| !f.is_empty() && normalize_path(f) == normalize_path(folder))
    })
}

pub(crate) fn folder_view(f: &FolderOk, m: &RecompManifest) -> RecompUnpackedFolder {
    let state = m
        .unpacked_folders
        .get(&normalize_path(&f.record.folder))
        .map(|r| r.state)
        .unwrap_or(f.record.state);
    RecompUnpackedFolder {
        path: f.record.folder.clone(),
        total_bytes: f.total_bytes,
        kept: state == RecompUnpackedFolderRecordState::Kept,
    }
}

/// The disc image is a file on disk (one moved or deleted by hand is not: there is nothing to delete).
async fn image_on_disk(path: &str) -> bool {
    is_file(path).await
}

impl Inner {
    /// The game "running" now is one of its recompilations (which do not read the image), not an emulator.
    pub(crate) fn recomp_running_for(&self, game_id: &str) -> bool {
        self.m.lock().playing.values().any(|g| g == game_id)
    }

    fn plan_options(&self, game_id: &str) -> ImagePlanOptions {
        ImagePlanOptions {
            recomp_running: self.recomp_running_for(game_id),
        }
    }

    /// Library games whose disc image a recompilation may replace: the started game and the games matched to it.
    fn image_games(&self, id: &str, launched: Option<&Game>) -> Vec<Game> {
        self.deps
            .library
            .games()
            .into_iter()
            .filter(|g| {
                has_disc_image(g)
                    && (launched.is_some_and(|l| l.id == g.id)
                        || self
                            .title_for_game(g)
                            .is_some_and(|t| t.entries.iter().any(|e| e == id)))
            })
            .collect()
    }

    /// Why `game`'s image must stay for the recompilation `rec`, or None when it may go: a setup program still
    /// installs from it, the recompilation reads it at every start (an argument, an environment variable, a copy
    /// into its folder), or it is not ready to play yet (a game file it needs is not chosen). `states`: its
    /// game-file states when known.
    pub(crate) async fn image_needed(
        &self,
        rec: &InstalledRecomp,
        entry: &RecompEntry,
        game: &Game,
        files: &[String],
        states: Option<&[GameFileState]>,
    ) -> Option<String> {
        let named = translate_vars! { "name" => &entry.name };
        if is_installer_record(entry, rec) {
            return Some(t_main("mainRecomp.imageStays.installsFromIt", Some(&named)));
        }
        let stays = match states {
            Some(states) => image_stays(states, files),
            None => image_stays(&self.states_for(entry, Some(rec), Some(game)).await, files),
        };
        match stays {
            Some(ImageStays::Reads) => Some(t_main("mainRecomp.imageStays.reads", Some(&named))),
            Some(ImageStays::NotReady) => {
                Some(t_main("mainRecomp.imageStays.needsFiles", Some(&named)))
            }
            None => None,
        }
    }

    /// Why the waiting question `offer` may no longer be answered with Delete (of its image), or None when it still
    /// may: the recompilation is gone, or the image is needed now (image_needed: its game files or program changed
    /// since it was asked). Checked again on every answer and whenever the waiting questions are listed.
    async fn offer_stale(
        &self,
        offer: &RecompImageOfferRecord,
        game: &Game,
        rec: Option<&InstalledRecomp>,
    ) -> Option<String> {
        let Some(rec) = rec else {
            return Some(tm("mainRecomp.busy.noLongerInstalled"));
        };
        let Some(entry) = self.effective_entry(&offer.recomp_id, Some(rec)).await else {
            return Some(tm("mainRecomp.busy.noLongerKnown"));
        };
        let image = offer
            .image
            .clone()
            .or_else(|| game.rom_path.clone())
            .unwrap_or_default();
        let plan = match &self.deps.original_image {
            Some(files) => files.plan(&game.id, self.plan_options(&game.id)).await.ok(),
            None => None,
        };
        let mut files = vec![image];
        if let Some(ImagePlan::Plan { paths, .. }) = plan {
            files.extend(paths);
        }
        self.image_needed(rec, &entry, game, &files, None).await
    }

    // --- "Delete the unpacked game folder" (image_offer.rs unpacked_folder_use) ----------------------------------

    /// The folder recompilation `id`'s setup program reads the unpacked game from (game_folder.rs), or None.
    pub(crate) fn setup_folder_of(&self, id: &str) -> Option<String> {
        unpacked_setup_for(id, Some(self.unpacked_setups()))
            .map(|setup| text(setup_game_folder(setup, self.home())))
    }

    /// The record of the game folder PlayOut itself unpacked for recompilation `id`'s setup program, when there is
    /// one and it is still that setup's folder (a folder path is never taken from the manifest alone), not already
    /// deleted.
    pub(crate) fn unpacked_record_of(
        &self,
        m: &RecompManifest,
        id: &str,
    ) -> Option<RecompUnpackedFolderRecord> {
        let folder = self.setup_folder_of(id)?;
        let r = m.unpacked_folders.get(&normalize_path(&folder))?;
        (normalize_path(&r.folder) == normalize_path(&folder)
            && r.state != RecompUnpackedFolderRecordState::Deleted)
            .then(|| r.clone())
    }

    /// Something uses a setup's game folder right now: a start of a recompilation with that setup folder is being
    /// prepared (the unpack runs then), its setup program or game is running, or the recompilation is installing or
    /// updating.
    fn folder_busy(&self, id: &str, folder: &str) -> Option<String> {
        let same = |other: &String| -> bool {
            other == id
                || self
                    .setup_folder_of(other)
                    .is_some_and(|f| normalize_path(f) == normalize_path(folder))
        };
        let (launching, setup_running, playing): (Vec<String>, Vec<String>, Vec<String>) = {
            let m = self.m.lock();
            (
                m.launching.iter().cloned().collect(),
                m.setup_running.iter().cloned().collect(),
                m.playing.keys().cloned().collect(),
            )
        };
        if launching.iter().any(same) {
            return Some(tm("mainRecomp.busy.preparing"));
        }
        if setup_running.iter().any(same) {
            return Some(tm("mainRecomp.busy.setupRunning"));
        }
        if playing.iter().any(same) {
            return Some(tm("mainRecomp.busy.gameRunning"));
        }
        if self.busy(id) {
            return Some(tm("mainRecomp.busy.installing"));
        }
        None
    }

    /// Whether the folder PlayOut unpacked for recompilation `id` may go now: `Ok` with its record and size when it
    /// may; `Why` when it must stay (or cannot go now); None when PlayOut unpacked no folder for it. It stays while
    /// the setup program is still what starts it, while the program that starts the game is not identified
    /// (exe_identified) or is not the program in use, while a game file it needs is not chosen, while it is used
    /// (unpacked_folder_use: the program, the folder it starts in, an install folder or a game file is in or around
    /// it), while it is busy (folder_busy) and when the folder guards refuse it (local_delete.rs: never a known
    /// folder, a drive's top, PlayOut's own folders, a link).
    pub(crate) async fn folder_of(
        &self,
        id: &str,
        m: &RecompManifest,
        game: Option<&Game>,
        states: Option<&[GameFileState]>,
    ) -> anyhow::Result<Option<FolderCheck>> {
        let Some(record) = self.unpacked_record_of(m, id) else {
            return Ok(None);
        };
        let why = |text: String| Ok(Some(FolderCheck::Why(text)));
        let files = match &self.deps.original_image {
            Some(files) if files.supports_folders() => files.clone(),
            _ => return why(tm("mainRecomp.folder.cannotDelete")),
        };
        let Some(rec) = m.installed.get(id) else {
            return why(tm("mainRecomp.folder.notInstalled"));
        };
        let Some(entry) = self.effective_entry(id, Some(rec)).await else {
            return why(tm("mainRecomp.folder.notKnown"));
        };
        let folder = record.folder.clone();
        if let Some(busy_why) = self.folder_busy(id, &folder) {
            return why(busy_why);
        }
        let named = translate_vars! { "name" => &entry.name };
        if is_installer_record(&entry, rec) {
            return why(t_main("mainRecomp.imageStays.installsFromIt", Some(&named)));
        }
        let profile_program = self.profile_program(rec).await;
        let program = program_of(rec, profile_program.as_deref())
            .program
            .filter(|p| !p.is_empty());
        let full: Option<String> = program.map(|p| text(exe_full_path(rec, &p)));
        let identified = match (&full, &rec.exe_identified) {
            (Some(full), Some(identified)) => identified.exe == normalize_path(full),
            _ => false,
        };
        let owner: Option<Game> = match game {
            Some(game) => Some(game.clone()),
            None => self.deps.library.get_game(&record.game_id),
        };
        let s: Vec<GameFileState> = match states {
            Some(states) => states.to_vec(),
            None => self.states_for(&entry, Some(rec), owner.as_ref()).await,
        };
        if s.iter().any(|x| !x.ready) {
            return why(t_main("mainRecomp.imageStays.needsFiles", Some(&named)));
        }
        let mut install_dirs: Vec<String> = m.installed.values().map(|r| r.dir.clone()).collect();
        install_dirs.push(text(self.root().await?));
        let mut game_files: Vec<String> = rec.game_files.values().map(|g| g.path.clone()).collect();
        game_files.extend(
            s.iter()
                .filter_map(|x| x.path.clone())
                .filter(|p| !p.is_empty()),
        );
        let used = unpacked_folder_use(
            &folder,
            &RecompDiskUse {
                program: if identified { full.clone() } else { None },
                cwd: full.as_ref().map(|full| {
                    if is_inside(&rec.dir, full) {
                        rec.dir.clone()
                    } else {
                        dirname(full)
                    }
                }),
                install_dirs,
                game_files,
            },
        );
        if let Some(used) = used {
            return why(used);
        }
        match files.folder_plan(std::path::Path::new(&folder)).await {
            Ok(UnpackedFolderPlan::Plan { total_bytes }) => Ok(Some(FolderCheck::Ok(FolderOk {
                record,
                total_bytes,
            }))),
            Ok(UnpackedFolderPlan::Refusal { refusal }) => why(refusal),
            Err(err) => why(message(&err)),
        }
    }

    /// The folder a question offers, as it may go now; None when it must stay now (or is gone).
    async fn offer_folder(
        &self,
        offer: &RecompImageOfferRecord,
        m: &RecompManifest,
    ) -> Option<FolderOk> {
        let folder = offer.folder.as_deref().filter(|f| !f.is_empty())?;
        let game = self.deps.library.get_game(&offer.game_id);
        let f = self
            .folder_of(&offer.recomp_id, m, game.as_ref(), None)
            .await
            .ok()
            .flatten()?
            .ok()?;
        (normalize_path(&f.record.folder) == normalize_path(folder)).then_some(f)
    }

    /// Ask about the disc images recompilation `id` no longer needs (each image once: an answered or waiting
    /// question is never asked again), and about the game folder PlayOut unpacked for its setup program once it no
    /// longer uses it (with the first image asked, else in a question of its own; once: a folder answered is not
    /// asked again). Images and folders in use (a conversion, a download queue, a running setup) are skipped for
    /// now.
    pub(crate) async fn offer_images(&self, id: &str, launched: &Game) -> anyhow::Result<()> {
        self.offer_images_for(id, Some(launched)).await
    }

    pub(crate) async fn offer_images_for(
        &self,
        id: &str,
        launched: Option<&Game>,
    ) -> anyhow::Result<()> {
        let Some(files) = self.deps.original_image.clone() else {
            return Ok(());
        };
        if self.disposed() {
            return Ok(());
        }
        // The games are matched to the recompilation through the catalog.
        self.ensure_catalog().await;
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let Some(rec) = m.installed.get(id) else {
            return Ok(());
        };
        let Some(entry) = self.effective_entry(id, Some(rec)).await else {
            return Ok(());
        };
        let mut fresh: Vec<(String, RecompImageOfferRecord)> = Vec::new();
        for game in self.image_games(id, launched) {
            let Some(image) = game.rom_path.clone() else {
                continue;
            };
            let key = image_offer_key(id, &image);
            if m.image_offers.contains_key(&key) {
                continue;
            }
            // The library may still name an image the player moved or deleted: there is nothing to delete.
            if !image_on_disk(&image).await {
                self.log().info(format!(
                    "recomp: {id}: not asking about {image} (it is no longer on disk)"
                ));
                continue;
            }
            let paths = match files.plan(&game.id, self.plan_options(&game.id)).await? {
                ImagePlan::Plan { paths, .. } => paths,
                ImagePlan::Refusal { refusal } => {
                    self.log().info(format!(
                        "recomp: {id}: not asking about {image} now ({refusal})"
                    ));
                    continue;
                }
            };
            let mut set = vec![image.clone()];
            set.extend(paths);
            if let Some(why) = self.image_needed(rec, &entry, &game, &set, None).await {
                self.log()
                    .info(format!("recomp: {id}: {image} stays ({why})"));
                continue;
            }
            fresh.push((
                key,
                RecompImageOfferRecord {
                    state: RecompImageOfferRecordState::Pending,
                    recomp_id: id.to_string(),
                    game_id: game.id.clone(),
                    image: Some(image),
                    folder: None,
                    at: self.now_iso(),
                },
            ));
        }
        if let Some(record) = self.unpacked_record_of(&m, id) {
            if record.state == RecompUnpackedFolderRecordState::Unpacked
                && !folder_asked(&m, &record.folder)
            {
                match self.folder_of(id, &m, launched, None).await? {
                    Some(FolderCheck::Ok(_)) => {
                        if let Some((_, first)) = fresh.first_mut() {
                            first.folder = Some(record.folder.clone());
                        } else {
                            fresh.push((
                                folder_offer_key(id, &record.folder),
                                RecompImageOfferRecord {
                                    state: RecompImageOfferRecordState::Pending,
                                    recomp_id: id.to_string(),
                                    game_id: record.game_id.clone(),
                                    image: None,
                                    folder: Some(record.folder.clone()),
                                    at: self.now_iso(),
                                },
                            ));
                        }
                    }
                    Some(FolderCheck::Why(why)) => {
                        self.log()
                            .info(format!("recomp: {id}: {} stays ({why})", record.folder));
                    }
                    None => {}
                }
            }
        }
        if fresh.is_empty() {
            return Ok(());
        }
        st_update(&st, |mm| {
            for (key, offer) in &fresh {
                mm.image_offers
                    .entry(key.clone())
                    .or_insert_with(|| offer.clone());
            }
        })
        .await?;
        let asked: Vec<String> = fresh
            .iter()
            .flat_map(|(_, o)| [o.image.clone(), o.folder.clone()])
            .flatten()
            .filter(|x| !x.is_empty())
            .collect();
        self.log().info(format!(
            "recomp: {id}: asking whether to delete {}",
            asked.join(", ")
        ));
        self.emit_image_offers().await
    }

    /// One waiting question as the renderer shows it (the files and their size, as they would go now). `game`: the
    /// game whose image may go (None: the image part is gone or must stay); `folder`: the unpacked folder that may
    /// go.
    pub(crate) async fn image_offer_view(
        &self,
        key: &str,
        offer: &RecompImageOfferRecord,
        game: Option<&Game>,
        rec: &InstalledRecomp,
        folder: Option<RecompUnpackedFolder>,
    ) -> RecompImageOffer {
        let owner: Option<Game> = match game {
            Some(game) => Some(game.clone()),
            None => self.deps.library.get_game(&offer.game_id),
        };
        let name = self
            .entry_of(&offer.recomp_id, Some(rec))
            .map(|e| e.name)
            .unwrap_or_else(|| offer.recomp_id.clone());
        let game_title = match &owner {
            Some(owner) => display_title(owner),
            None => unpacked_setup_for(&offer.recomp_id, Some(self.unpacked_setups()))
                .map(|s| s.game.clone())
                .unwrap_or_else(|| name.clone()),
        };
        let mut view = RecompImageOffer {
            key: key.to_string(),
            recomp_id: offer.recomp_id.clone(),
            recomp_name: name,
            game_id: offer.game_id.clone(),
            game_title,
            file_name: None,
            files: Vec::new(),
            total_bytes: None,
            folder,
            at: offer.at.clone(),
        };
        let (Some(game), Some(image)) = (game, offer.image.as_deref().filter(|i| !i.is_empty()))
        else {
            return view;
        };
        let plan = match &self.deps.original_image {
            Some(files) => files.plan(&game.id, self.plan_options(&game.id)).await.ok(),
            None => None,
        };
        let (paths, mut total_bytes, planned): (Vec<String>, Option<u64>, bool) = match plan {
            Some(ImagePlan::Plan { paths, total_bytes }) => (
                if paths.is_empty() {
                    vec![image.to_string()]
                } else {
                    paths
                },
                total_bytes,
                true,
            ),
            _ => (vec![image.to_string()], None, false),
        };
        let main = paths
            .iter()
            .find(|p| normalize_path(p) == normalize_path(image))
            .cloned();
        let ordered: Vec<String> = match main {
            Some(main) => {
                let mut ordered = vec![main.clone()];
                ordered.extend(paths.iter().filter(|p| **p != main).cloned());
                ordered
            }
            None => paths,
        };
        if total_bytes.is_none() && !planned {
            total_bytes = tokio::fs::metadata(image).await.ok().map(|st| st.len());
        }
        view.file_name = Some(basename(image));
        view.files = ordered.iter().map(|p| basename(p)).collect();
        view.total_bytes = total_bytes;
        view
    }

    /// The library game of a waiting question while it still holds that image, else None (the image part is stale).
    fn offer_game(&self, offer: &RecompImageOfferRecord) -> Option<Game> {
        let image = offer.image.as_deref().filter(|i| !i.is_empty())?;
        let game = self.deps.library.get_game(&offer.game_id)?;
        (has_disc_image(&game)
            && game
                .rom_path
                .as_deref()
                .is_some_and(|rom| normalize_path(rom) == normalize_path(image)))
        .then_some(game)
    }

    /// The image part of a question while it may still be answered with Delete: its game; else why not ("gone").
    async fn image_part(
        &self,
        offer: &RecompImageOfferRecord,
        rec: Option<&InstalledRecomp>,
    ) -> ImagePart {
        let game = self.offer_game(offer);
        // No longer on disk (moved into the recompilation's folder or deleted by hand): nothing left to offer.
        let Some(game) = game else {
            return ImagePart::Why("gone".to_string());
        };
        if !image_on_disk(offer.image.as_deref().unwrap_or("")).await {
            return ImagePart::Why("gone".to_string());
        }
        match self.offer_stale(offer, &game, rec).await {
            Some(why) if !why.is_empty() => ImagePart::Why(why),
            _ => ImagePart::Game(Box::new(game)),
        }
    }

    /// The waiting questions. A question whose recompilation is gone, or whose image is gone or needed now
    /// (offer_stale: its game files or program changed since) and whose folder (if any) must stay now (folder_of),
    /// is dropped (a later trigger may ask again); one with a part left shows that part only.
    pub(crate) async fn pending_image_offers(&self) -> anyhow::Result<Vec<RecompImageOffer>> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let mut out: Vec<RecompImageOffer> = Vec::new();
        let mut stale: Vec<String> = Vec::new();
        for (key, offer) in &m.image_offers {
            if offer.state != RecompImageOfferRecordState::Pending {
                continue;
            }
            let rec = m.installed.get(&offer.recomp_id);
            let image = if offer.image.as_deref().is_some_and(|i| !i.is_empty()) {
                Some(self.image_part(offer, rec).await)
            } else {
                None
            };
            let folder = match rec {
                Some(_) => self.offer_folder(offer, &m).await,
                None => None,
            };
            let image_game: Option<&Game> = match &image {
                Some(ImagePart::Game(game)) => Some(game),
                _ => None,
            };
            let shown = match rec {
                Some(rec) if image_game.is_some() || folder.is_some() => Some(rec),
                _ => None,
            };
            let Some(rec) = shown else {
                if let Some(ImagePart::Why(why)) = &image {
                    if why != "gone" {
                        self.log().info(format!(
                            "recomp: {}: no longer asking about {} ({why})",
                            offer.recomp_id,
                            offer.image.as_deref().unwrap_or("")
                        ));
                    }
                }
                stale.push(key.clone());
                continue;
            };
            out.push(
                self.image_offer_view(
                    key,
                    offer,
                    image_game,
                    rec,
                    folder.as_ref().map(|f| folder_view(f, &m)),
                )
                .await,
            );
        }
        if !stale.is_empty() {
            st_update(&st, |mm| {
                for key in &stale {
                    if mm
                        .image_offers
                        .get(key)
                        .is_some_and(|o| o.state == RecompImageOfferRecordState::Pending)
                    {
                        mm.image_offers.shift_remove(key);
                    }
                }
            })
            .await?;
        }
        Ok(out)
    }

    pub(crate) async fn emit_image_offers(&self) -> anyhow::Result<()> {
        let offers = self.pending_image_offers().await?;
        self.deps
            .events
            .emit(PlayOutEvent::RecompImageOffers(RecompImageOffersPayload {
                offers,
            }));
        Ok(())
    }

    /// Recompilation `id`'s game files or program changed: a question waiting for it is checked again
    /// (pending_image_offers).
    pub(crate) async fn recheck_image_offers(&self, id: &str) -> anyhow::Result<()> {
        let st = self.state().await?;
        let m = st_read(&st).await?;
        if m.image_offers
            .values()
            .any(|o| o.state == RecompImageOfferRecordState::Pending && o.recomp_id == id)
        {
            self.emit_image_offers().await?;
        }
        Ok(())
    }

    /// `mark` of answer_image_offer: the question's state, and the folder's when it is given.
    async fn mark_offer(
        &self,
        st: &Arc<dyn RecompState>,
        key: &str,
        offer: &RecompImageOfferRecord,
        next: RecompImageOfferRecordState,
        folder_next: Option<RecompUnpackedFolderRecordState>,
    ) -> anyhow::Result<()> {
        st_update(st, |mm| {
            if let Some(o) = mm.image_offers.get_mut(key) {
                o.state = next;
            }
            if let (Some(folder_next), Some(folder)) = (
                folder_next,
                offer.folder.as_deref().filter(|f| !f.is_empty()),
            ) {
                set_folder_state(mm, folder, folder_next);
            }
        })
        .await?;
        Ok(())
    }

    /// The question showed the folder (it may go now).
    async fn folder_shown(
        &self,
        st: &Arc<dyn RecompState>,
        offer: &RecompImageOfferRecord,
    ) -> bool {
        if offer.folder.as_deref().is_none_or(str::is_empty) {
            return false;
        }
        match st_read(st).await {
            Ok(m) => self.offer_folder(offer, &m).await.is_some(),
            Err(_) => false,
        }
    }

    /// The question showed the image (image_part: the question shows the folder alone while the image must stay).
    async fn image_shown(&self, st: &Arc<dyn RecompState>, offer: &RecompImageOfferRecord) -> bool {
        if offer.image.as_deref().is_none_or(str::is_empty) {
            return false;
        }
        let Ok(m) = st_read(st).await else {
            return false;
        };
        matches!(
            self.image_part(offer, m.installed.get(&offer.recomp_id))
                .await,
            ImagePart::Game(_)
        )
    }

    /// The question asked about the folder alone: its image part goes back to unasked (a later trigger may ask).
    async fn forget_image(
        &self,
        st: &Arc<dyn RecompState>,
        key: &str,
        offer: &RecompImageOfferRecord,
        folder_next: RecompUnpackedFolderRecordState,
    ) -> anyhow::Result<()> {
        st_update(st, |mm| {
            if mm
                .image_offers
                .get(key)
                .is_some_and(|o| o.state == RecompImageOfferRecordState::Pending)
            {
                mm.image_offers.shift_remove(key);
            }
            if let Some(folder) = offer.folder.as_deref().filter(|f| !f.is_empty()) {
                set_folder_state(mm, folder, folder_next);
            }
        })
        .await?;
        Ok(())
    }

    /// Answer a question. Keep it remembers every item it asked about. A delete checks again what it moves first
    /// (nothing moves when one of them must stay now), moves the folder before the image (the image can unpack it
    /// again), and remembers the item it left out as kept.
    pub(crate) async fn answer_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> anyhow::Result<RecompAnswerResult> {
        let st = self.state().await?;
        let offer = match st_read(&st).await?.image_offers.get(key) {
            Some(offer) if offer.state == RecompImageOfferRecordState::Pending => offer.clone(),
            _ => return Ok(result(false, tm("mainRecomp.offer.answered"))),
        };
        let image: Option<String> = offer.image.clone().filter(|i| !i.is_empty());
        let folder: Option<String> = offer.folder.clone().filter(|f| !f.is_empty());
        let name = match &image {
            Some(image) => basename(image),
            None => "the unpacked game folder".to_string(),
        };
        // An item is remembered as kept only when the player saw it in the question (it may go now): the folder
        // (offer_folder) and the image (image_part: the question shows the folder alone while the image must stay).
        if answer == RecompImageOfferAnswer::Keep {
            let saw_folder = self.folder_shown(&st, &offer).await;
            if image.is_some() && saw_folder && !self.image_shown(&st, &offer).await {
                self.forget_image(&st, key, &offer, RecompUnpackedFolderRecordState::Kept)
                    .await?;
            } else {
                self.mark_offer(
                    &st,
                    key,
                    &offer,
                    RecompImageOfferRecordState::Kept,
                    saw_folder.then_some(RecompUnpackedFolderRecordState::Kept),
                )
                .await?;
            }
            let kept: Vec<String> = [image.clone(), folder.clone()]
                .into_iter()
                .flatten()
                .collect();
            self.log().info(format!(
                "recomp: {}: keeping {}",
                offer.recomp_id,
                kept.join(" and ")
            ));
            self.emit_image_offers().await?;
            return Ok(result(
                true,
                format!(
                    "Kept {}",
                    if image.is_some() {
                        name
                    } else {
                        folder.unwrap_or_default()
                    }
                ),
            ));
        }
        let want_image = matches!(
            answer,
            RecompImageOfferAnswer::Delete | RecompImageOfferAnswer::DeleteBoth
        );
        let want_folder = matches!(
            answer,
            RecompImageOfferAnswer::DeleteFolder | RecompImageOfferAnswer::DeleteBoth
        );
        if want_folder && folder.is_none() {
            return Ok(result(false, tm("mainRecomp.offer.noFolder")));
        }
        if want_image && image.is_none() {
            return Ok(result(false, tm("mainRecomp.offer.noImage")));
        }
        if self.deps.original_image.is_none() {
            return Ok(result(false, tm("mainRecomp.offer.noFiles")));
        }
        // From the check until the folder has moved, no start of a recompilation using it gets in (launch).
        let reserved: Option<String> = match (&folder, want_folder) {
            (Some(folder), true) => Some(normalize_path(folder)),
            _ => None,
        };
        if let Some(reserved) = &reserved {
            let mut mm = self.m.lock();
            if mm.deleting_folders.contains(reserved) {
                return Ok(result(
                    false,
                    t_main(
                        "mainRecomp.offer.alreadyMoving",
                        Some(&translate_vars! { "folder" => folder.as_deref().unwrap_or("") }),
                    ),
                ));
            }
            mm.deleting_folders.insert(reserved.clone());
        }
        let mut hold_id: Option<String> = None;
        let answered = self
            .answer_delete(&st, key, &offer, answer, &name, &mut hold_id)
            .await;
        if let Some(reserved) = &reserved {
            self.m.lock().deleting_folders.remove(reserved);
        }
        // Once moved aside, the test always runs (and takes the hold out of active_holds), even when a manifest
        // write after the move failed: a hold is never left 'testing' with no question and no test.
        if let (Some(hold_id), Some(me)) = (hold_id, self.arc()) {
            detach(async move { me.run_test(&hold_id, true).await });
        }
        answered
    }

    /// The delete answers of answer_image_offer (its `try` block). `hold_id` is set once files were moved aside.
    async fn answer_delete(
        &self,
        st: &Arc<dyn RecompState>,
        key: &str,
        offer: &RecompImageOfferRecord,
        answer: RecompImageOfferAnswer,
        name: &str,
        hold_id: &mut Option<String>,
    ) -> anyhow::Result<RecompAnswerResult> {
        let Some(files) = self.deps.original_image.clone() else {
            return Ok(result(false, tm("mainRecomp.offer.noFiles")));
        };
        let image: Option<&str> = offer.image.as_deref().filter(|i| !i.is_empty());
        let folder: Option<&str> = offer.folder.as_deref().filter(|f| !f.is_empty());
        let want_image = matches!(
            answer,
            RecompImageOfferAnswer::Delete | RecompImageOfferAnswer::DeleteBoth
        );
        let want_folder = matches!(
            answer,
            RecompImageOfferAnswer::DeleteFolder | RecompImageOfferAnswer::DeleteBoth
        );
        let moved_folder: Option<&str> = if want_folder { folder } else { None };
        // Asked a while ago (a question waits across restarts): what holds now decides. The catalog first, so the
        // recompilation's game files are its real ones.
        self.ensure_catalog().await;
        let m = st_read(st).await?;
        let rec = m.installed.get(&offer.recomp_id);
        let mut game: Option<Game> = None;
        if want_image {
            match self.image_part(offer, rec).await {
                ImagePart::Why(why) => {
                    // Gone, or needed now: the image part is dropped; a question with nothing else to offer goes.
                    if folder.is_none() || rec.is_none() {
                        st_update(st, |mm| {
                            if mm
                                .image_offers
                                .get(key)
                                .is_some_and(|o| o.state == RecompImageOfferRecordState::Pending)
                            {
                                mm.image_offers.shift_remove(key);
                            }
                        })
                        .await?;
                    }
                    self.emit_image_offers().await?;
                    if why == "gone" {
                        return Ok(result(
                            false,
                            t_main(
                                "mainRecomp.offer.gameGone",
                                Some(&translate_vars! { "name" => name }),
                            ),
                        ));
                    }
                    self.log().info(format!(
                        "recomp: {}: not deleting {} ({why})",
                        offer.recomp_id,
                        image.unwrap_or("")
                    ));
                    return Ok(result(
                        false,
                        t_main(
                            "mainRecomp.offer.mustStay",
                            Some(&translate_vars! { "name" => name, "why" => &why }),
                        ),
                    ));
                }
                ImagePart::Game(part) => game = Some(*part),
            }
        }
        if let Some(folder) = moved_folder {
            let why: Option<String> = match rec {
                None => Some(tm("mainRecomp.busy.noLongerInstalled")),
                Some(_) => {
                    let owner = self.deps.library.get_game(&offer.game_id);
                    match self
                        .folder_of(&offer.recomp_id, &m, owner.as_ref(), None)
                        .await?
                    {
                        None => Some(tm("mainRecomp.offer.notUnpacked")),
                        Some(FolderCheck::Why(why)) => Some(why),
                        Some(FolderCheck::Ok(f)) => (normalize_path(&f.record.folder)
                            != normalize_path(folder))
                        .then(|| tm("mainRecomp.offer.otherFolder")),
                    }
                }
            };
            if let Some(why) = why.filter(|w| !w.is_empty()) {
                self.log().info(format!(
                    "recomp: {}: not deleting {folder} ({why})",
                    offer.recomp_id
                ));
                self.emit_image_offers().await?;
                return Ok(result(
                    false,
                    t_main(
                        "mainRecomp.offer.folderMustStay",
                        Some(&translate_vars! { "folder" => folder, "why" => &why }),
                    ),
                ));
            }
        }
        // Only the folder goes: the image is remembered as kept when the question showed it (else it is asked
        // later).
        let saw_image =
            answer == RecompImageOfferAnswer::DeleteFolder && self.image_shown(st, offer).await;
        let mut outcome = result(true, String::new());
        // The test run (held_files.rs): moved aside, not to the Recycle Bin, until the recompilation runs without
        // it.
        if self.hold_mode(want_folder) {
            match self
                .hold_for_test(key, offer, game.as_ref(), moved_folder)
                .await?
            {
                HoldAttempt::Refused { message } => {
                    self.emit_image_offers().await?;
                    return Ok(result(false, message));
                }
                HoldAttempt::Held {
                    hold_id: held,
                    message,
                } => {
                    *hold_id = Some(held);
                    outcome = result(true, message);
                }
            }
            if let Some(folder) = moved_folder {
                st_update(st, |mm| {
                    set_folder_state(mm, folder, RecompUnpackedFolderRecordState::Deleted)
                })
                .await?;
            }
        } else if let Some(folder) = moved_folder {
            let moved = files.trash_folder(std::path::Path::new(folder)).await?;
            if !moved.ok {
                self.emit_image_offers().await?;
                return Ok(moved);
            }
            st_update(st, |mm| {
                set_folder_state(mm, folder, RecompUnpackedFolderRecordState::Deleted)
            })
            .await?;
            self.log().info(format!(
                "recomp: {}: {folder} moved to the Recycle Bin",
                offer.recomp_id
            ));
            outcome = result(
                true,
                t_main(
                    "mainRecomp.offer.movedFolder",
                    Some(&translate_vars! { "folder" => folder }),
                ),
            );
        }
        if let (Some(game), None) = (&game, hold_id.as_ref()) {
            let trashed = files
                .trash(&game.id, &offer.recomp_id, self.plan_options(&game.id))
                .await?;
            if trashed.ok {
                self.log().info(format!(
                    "recomp: {}: {} moved to the Recycle Bin",
                    offer.recomp_id,
                    image.unwrap_or("")
                ));
            }
            outcome = if !want_folder {
                trashed
            } else if trashed.ok {
                result(
                    true,
                    t_main(
                        "mainRecomp.offer.movedBoth",
                        Some(&translate_vars! {
                            "name" => name,
                            "folder" => folder.unwrap_or(""),
                        }),
                    ),
                )
            } else {
                result(
                    false,
                    t_main(
                        "mainRecomp.offer.movedFolderNotImage",
                        Some(&translate_vars! {
                            "folder" => folder.unwrap_or(""),
                            "name" => name,
                            "error" => &trashed.message,
                        }),
                    ),
                )
            };
        }
        // The question is answered once what was chosen moved; the item a delete left out is remembered as kept.
        match answer {
            RecompImageOfferAnswer::Delete if outcome.ok => {
                let folder_next = self
                    .folder_shown(st, offer)
                    .await
                    .then_some(RecompUnpackedFolderRecordState::Kept);
                self.mark_offer(
                    st,
                    key,
                    offer,
                    RecompImageOfferRecordState::Deleted,
                    folder_next,
                )
                .await?;
            }
            RecompImageOfferAnswer::DeleteFolder => {
                if image.is_some() && !saw_image {
                    self.forget_image(st, key, offer, RecompUnpackedFolderRecordState::Deleted)
                        .await?;
                } else {
                    self.mark_offer(
                        st,
                        key,
                        offer,
                        if image.is_some() {
                            RecompImageOfferRecordState::Kept
                        } else {
                            RecompImageOfferRecordState::Deleted
                        },
                        None,
                    )
                    .await?;
                }
            }
            RecompImageOfferAnswer::DeleteBoth if outcome.ok => {
                self.mark_offer(st, key, offer, RecompImageOfferRecordState::Deleted, None)
                    .await?;
            }
            _ => {}
        }
        self.emit_image_offers().await?;
        self.changed(vec![offer.recomp_id.clone()]);
        Ok(outcome)
    }
}
