// service.ts — "launch" and "the program it starts".

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use playout_shared::recomp::{
    GameFileSource, GameFileState, InstalledRecomp, RecompEntry, RecompExeChosen,
    RecompExecutableSource, RecompExecutables, RecompGameFileChoice, RecompLaunchFailure,
    RecompLaunchResult, RecompProgress, RecompProgressPhase, RecompSaveSource,
};
use playout_shared::translate_vars;
use playout_shared::types::Game;

use crate::emulation::rom_scanner::rom_game_folder;
use crate::i18n::t_main;
use crate::launcher::launcher::{build_spawn_command, SpawnError};
use crate::launcher::types::ChildProcess;
use crate::recomp::cloud::SyncDirection;
use crate::recomp::executables::{
    automatic_exe, check_exe_choice, choose_exe, confirm_exe, exe_full_path, exe_unclear,
    is_exe_file, is_user_exe, list_executables, program_of,
};
use crate::recomp::game_folder::{
    copy_folder, find_setup_image, helper_extractor, is_folder, marker_present, unpack_setup_game,
    unpacked_setup_for, ExtractImage, OnPercent, UnpackDeps, UnpackResult, UnpackedGameSetup,
};
use crate::recomp::gamefiles::{apply_copies, prepare_launch};
use crate::recomp::image_offer::{count_start, note_player_exe};
use crate::recomp::install::find_exe;
use crate::recomp::match_::default_preferred;
use crate::recomp::saves::{detect_save_folders, snapshot_save_candidates, SaveSnapshot};
use crate::recomp::state::{RecompUnpackedFolderRecord, RecompUnpackedFolderRecordState};
use crate::util::paths::{is_inside, normalize_path};

use super::{
    basename, detach, dirname, extname, is_file, is_installer_record, message, st_read, st_update,
    st_update_with, text, tm, tm_err, Inner, RecompSpawnOptions, SESSION_WAIT_MAX_MS,
};

/// Told the game's process once it started (the test run after Delete watches it).
pub(crate) type OnSpawn = Box<dyn FnOnce(ChildProcess) + Send>;

fn failed(reason: RecompLaunchFailure, message: String) -> RecompLaunchResult {
    RecompLaunchResult::Failed { reason, message }
}

/// Node's `spawn` as the service uses it: detached, its streams going nowhere, the extra variables on top of
/// PlayOut's own environment.
fn node_spawn(
    file: &str,
    args: &[String],
    options: &RecompSpawnOptions,
) -> Result<ChildProcess, SpawnError> {
    let mut command = tokio::process::Command::new(file);
    #[cfg(windows)]
    {
        // What libuv sets for `detached` (the child gets no console and its own process group).
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        if options.windows_verbatim_arguments {
            for arg in args {
                command.raw_arg(arg);
            }
        } else {
            command.args(args);
        }
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        command.args(args);
        // The child leads its own process group, so it outlives PlayOut.
        #[cfg(unix)]
        command.process_group(0);
    }
    if !options.cwd.as_os_str().is_empty() {
        command.current_dir(&options.cwd);
    }
    command.envs(options.env.iter());
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match command.spawn() {
        Ok(child) => Ok(ChildProcess::from_tokio(child)),
        Err(err) => Err(SpawnError::from_io(file, &err)),
    }
}

/// Takes a recompilation out of `launching` when its start ends, however it ends.
struct Reserved<'a> {
    inner: &'a Inner,
    id: String,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.inner.m.lock().launching.shift_remove(&self.id);
    }
}

impl Inner {
    // --- launch ---------------------------------------------------------------------------------------------------

    fn spawn_detached(
        &self,
        file: &str,
        args: &[String],
        cwd: &Path,
        env: IndexMap<String, String>,
    ) -> Result<ChildProcess, SpawnError> {
        let command = match build_spawn_command(file, args) {
            Ok(command) => command,
            Err(error) => return Err(SpawnError::new("", error.message)),
        };
        let options = RecompSpawnOptions {
            cwd: cwd.to_path_buf(),
            env,
            windows_verbatim_arguments: command.verbatim,
        };
        match &self.deps.spawn {
            Some(spawn) => spawn(&command.file, &command.args, &options),
            None => node_spawn(&command.file, &command.args, &options),
        }
    }

    async fn wait_for_session_end(&self, game_id: &str) {
        let poll = Duration::from_millis(self.deps.session_poll_ms.unwrap_or(3000));
        let until = tokio::time::Instant::now() + Duration::from_millis(SESSION_WAIT_MAX_MS);
        while !self.disposed()
            && self
                .deps
                .launcher
                .running()
                .is_some_and(|r| r.game_id == game_id)
            && tokio::time::Instant::now() < until
        {
            tokio::time::sleep(poll).await;
        }
    }

    /// After the play session: find the save folders when none were known, then copy them to the Emulation folder.
    async fn after_play(&self, id: &str, before: Option<SaveSnapshot>) {
        let done: anyhow::Result<()> = async {
            let st = self.state().await?;
            let Some(rec) = st_read(&st).await?.installed.get(id).cloned() else {
                return Ok(());
            };
            if let Some(before) = &before {
                let entry = self.entry_or_stub(id, &rec);
                let ctx = self.save_ctx(&rec);
                let after = snapshot_save_candidates(
                    &entry,
                    &rec,
                    &ctx.folders,
                    self.deps.documents.as_deref(),
                )
                .await;
                let found = detect_save_folders(before, &after, &rec, &ctx);
                if !found.is_empty() {
                    self.log()
                        .info(format!("recomp: {id} saves in {}", found.join(", ")));
                    st_update(&st, |m| {
                        if let Some(r) = m.installed.get_mut(id) {
                            if r.save_paths.is_empty() {
                                r.save_paths = found.clone();
                                r.save_source = Some(RecompSaveSource::Detected);
                            }
                        }
                    })
                    .await?;
                }
            }
            let m = st_read(&st).await?;
            if m.installed.get(id).is_some_and(|r| r.cloud.enabled) {
                self.sync_now(id, SyncDirection::AfterPlay).await?;
            }
            Ok(())
        }
        .await;
        if let Err(err) = done {
            self.log()
                .warn(format!("recomp: after playing {id}: {}", message(&err)));
        }
        self.changed(vec![id.to_string()]);
        if let Some(after_played) = &self.deps.after_played {
            after_played(id);
        }
    }

    // --- the program it starts ------------------------------------------------------------------------------------

    pub(crate) async fn executables_of(&self, id: &str) -> anyhow::Result<RecompExecutables> {
        let rec = self.require_installed(id).await?;
        let entry = self.entry_or_stub(id, &rec);
        let program = self.profile_program(&rec).await;
        Ok(list_executables(&rec, &entry, program.as_deref()).await)
    }

    /// The user's program choice (`path` checked: an existing .exe), or Automatic (None).
    pub(crate) async fn set_executable(
        &self,
        id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<RecompExecutables> {
        let st = self.state().await?;
        let before = self.require_installed(id).await?;
        let exe: Option<String> = match path {
            None => None,
            Some(path) => Some(check_exe_choice(&before, path).await?),
        };
        let mut fallback: Option<String> = None;
        if exe.is_none()
            && before.exe_chosen == Some(RecompExeChosen::User)
            && before.auto_exe.is_none()
        {
            let entry = self.entry_or_stub(id, &before);
            fallback = find_exe(&before.dir, entry.exe.as_deref(), &entry).await;
        }
        let profile_program = self.profile_program(&before).await;
        st_update_with(&st, |m| {
            let Some(rec) = m.installed.get_mut(id) else {
                return Err(tm_err("mainRecomp.notInstalled"));
            };
            match &exe {
                None => automatic_exe(rec, fallback.as_deref()),
                Some(exe) => choose_exe(rec, exe),
            }
            // The player identified the program (picked it, or confirmed PlayOut's pick with Automatic).
            let program = program_of(rec, profile_program.as_deref()).program;
            if let Some(program) = program.filter(|p| !p.is_empty()) {
                let full = text(exe_full_path(rec, &program));
                note_player_exe(rec, &full);
            }
            Ok(())
        })
        .await?;
        self.log().info(match &exe {
            None => format!("recomp: {id} starts PlayOut's pick of its program again"),
            Some(exe) => format!("recomp: {id} starts {exe} (chosen by the user)"),
        });
        self.changed(vec![id.to_string()]);
        // The disc image question waits for the program's third start; one already waiting is checked again (the
        // program it asked for may be a setup program now); a failure here never fails the choice.
        if let Err(err) = self.recheck_image_offers(id).await {
            self.log().warn(format!(
                "recomp: {id}: could not check its disc image ({})",
                message(&err)
            ));
        }
        self.executables_of(id).await
    }

    /// `on_spawn`: the game's process once it started (the test run after Delete watches it).
    pub(crate) async fn launch(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
        on_spawn: Option<OnSpawn>,
    ) -> anyhow::Result<RecompLaunchResult> {
        let game = self.game_of(game_id)?;
        self.ensure_catalog().await;
        let st = self.state().await?;
        let m = st_read(&st).await?;
        let id: String = match recomp_id.filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => {
                let Some(title) = self.title_for_game(&game) else {
                    return Ok(failed(
                        RecompLaunchFailure::NotInstalled,
                        tm("mainRecomp.launch.noRecomp"),
                    ));
                };
                let installed_ids: Vec<String> = m.installed.keys().cloned().collect();
                let chosen = default_preferred(
                    &title,
                    &installed_ids,
                    m.preferred.get(&title.key).map(String::as_str),
                );
                // The chosen one when it is installed, else the first installed one (as the UP button picks).
                if m.installed.contains_key(&chosen) {
                    chosen
                } else {
                    title
                        .entries
                        .iter()
                        .find(|e| m.installed.contains_key(e.as_str()))
                        .cloned()
                        .unwrap_or(chosen)
                }
            }
        };
        let rec = m.installed.get(&id).cloned();
        let entry = self.effective_entry(&id, rec.as_ref()).await;
        let name = match &entry {
            Some(entry) => entry.name.clone(),
            None => tm("mainRecomp.launch.defaultName"),
        };
        let (Some(rec), Some(entry)) = (rec, entry) else {
            return Ok(failed(
                RecompLaunchFailure::NotInstalled,
                t_main(
                    "mainRecomp.launch.notInstalled",
                    Some(&translate_vars! { "name" => &name }),
                ),
            ));
        };
        let setup_folder = self.setup_folder_of(&id);
        {
            // Checked and reserved in one step: nothing else gets in between.
            let mut mm = self.m.lock();
            // A start already under way (a setup's game disc being unpacked can take minutes and shows as
            // 'extracting'): say so instead of the busy message below, which would read as an install or update.
            if mm.launching.contains(&id) {
                return Ok(failed(
                    RecompLaunchFailure::Running,
                    t_main(
                        "mainRecomp.launch.alreadyStarting",
                        Some(&translate_vars! { "name" => &name }),
                    ),
                ));
            }
            let installing = mm.progress.get(&id).is_some_and(|p| {
                p.phase != RecompProgressPhase::Done && p.phase != RecompProgressPhase::Failed
            });
            if installing || self.importing(&id) {
                return Ok(failed(
                    RecompLaunchFailure::Running,
                    t_main(
                        "mainRecomp.launch.installing",
                        Some(&translate_vars! { "name" => &name }),
                    ),
                ));
            }
            if let Some(folder) = &setup_folder {
                if mm.deleting_folders.contains(&normalize_path(folder)) {
                    return Ok(failed(
                        RecompLaunchFailure::Running,
                        t_main(
                            "mainRecomp.launch.movingSetup",
                            Some(&translate_vars! { "folder" => folder, "name" => &name }),
                        ),
                    ));
                }
            }
            if mm.playing.contains_key(&id) {
                return Ok(failed(
                    RecompLaunchFailure::Running,
                    t_main(
                        "mainRecomp.launch.alreadyRunning",
                        Some(&translate_vars! { "name" => &name }),
                    ),
                ));
            }
            // Reserved until it runs (then `playing` holds it) or the start stops: no second start, update or
            // uninstall gets in while the game files, save copy and program are prepared.
            mm.launching.insert(id.clone());
        }
        let _reserved = Reserved {
            inner: self,
            id: id.clone(),
        };
        self.start_reserved(&game, &id, &rec, &entry, &name, on_spawn)
            .await
    }

    /// Before a setup program that takes the game unpacked (game_folder.rs): when the game is not unpacked where it
    /// looks yet and the library has the game's disc image, unpack it there (progress as 'extracting' reports).
    /// Answers what to tell the player when that failed, else None (also when there is no image: as before).
    async fn prepare_setup_game(
        &self,
        game: &Game,
        id: &str,
        setup: &UnpackedGameSetup,
        name: &str,
    ) -> Option<String> {
        let home = self.home();
        if marker_present(setup, &home).await {
            return None;
        }
        let games = self.deps.library.games();
        let image = find_setup_image(setup, game, &games, |g: &Game| {
            self.title_for_game(g)
                .is_some_and(|t| t.entries.iter().any(|e| e == id))
        })
        .await;
        let Some(image) = image else {
            self.log().info(format!(
                "recomp: no {} image of {} in the library for {id}",
                setup.platform, setup.game
            ));
            return None;
        };
        let extract: Option<ExtractImage> = if is_folder(&image).await {
            Some(Arc::new(copy_folder))
        } else {
            self.deps.extract_xbox_image.clone().or_else(|| {
                self.deps
                    .xbox_helper
                    .as_ref()
                    .map(|helper| helper_extractor(helper.clone(), None))
            })
        };
        let Some(extract) = extract else {
            return Some(t_main(
                "mainRecomp.setup.noHelper",
                Some(&translate_vars! { "game" => &setup.game }),
            ));
        };
        if self.disposed() || self.controller.is_cancelled() {
            return None;
        }
        let what = translate_vars! { "game" => &setup.game, "name" => name };
        // The install's last report (it may carry the unverified-download warning) is put back when the unpack
        // ends, and its warning stays on the unpack's reports meanwhile.
        let before = self.m.lock().progress.get(id).cloned();
        let warning: Option<String> = before.as_ref().and_then(|p| p.warning.clone());
        self.report(RecompProgress {
            phase: RecompProgressPhase::Extracting,
            progress: Some(0.0),
            message: Some(t_main("mainRecomp.setup.preparing", Some(&what))),
            warning: warning.clone(),
            ..Inner::base_progress(id)
        });
        let on_percent: OnPercent = {
            let last = AtomicI64::new(-1);
            let weak = self.weak.clone();
            let id = id.to_string();
            let warning = warning.clone();
            let unpacking = t_main("mainRecomp.setup.unpacking", Some(&what));
            Arc::new(move |percent: f64| {
                let p = if percent.is_nan() {
                    0
                } else {
                    percent.floor().clamp(0.0, 100.0) as i64
                };
                if last.swap(p, Ordering::SeqCst) == p {
                    return;
                }
                if let Some(me) = weak.upgrade() {
                    me.report(RecompProgress {
                        phase: RecompProgressPhase::Extracting,
                        progress: Some(p as f64 / 100.0),
                        message: Some(unpacking.clone()),
                        warning: warning.clone(),
                        ..Inner::base_progress(&id)
                    });
                }
            })
        };
        let result = unpack_setup_game(
            setup,
            &image,
            UnpackDeps {
                home,
                extract,
                log: self.deps.log.clone(),
                on_percent: Some(on_percent),
                signal: Some(self.controller.clone()),
            },
        )
        .await;
        self.report(before.unwrap_or_else(|| RecompProgress {
            phase: RecompProgressPhase::Done,
            progress: Some(1.0),
            warning,
            ..Inner::base_progress(id)
        }));
        match result {
            UnpackResult::Ok { folder } => {
                let folder = text(folder);
                // PlayOut made this folder: only such a folder is ever offered for deletion ("Delete the unpacked
                // game folder"). The library as it is now: the unpack can take minutes.
                let owner_id = self
                    .deps
                    .library
                    .games()
                    .iter()
                    .find(|g| match g.rom_path.as_deref().filter(|p| !p.is_empty()) {
                        Some(rom) => {
                            rom == image || rom_game_folder(rom, *g).as_deref() == Some(&image)
                        }
                        None => false,
                    })
                    .map(|g| g.id.clone())
                    .unwrap_or_else(|| game.id.clone());
                let stored: anyhow::Result<()> = async {
                    let st = self.state().await?;
                    let at = self.now_iso();
                    st_update(&st, |mm| {
                        mm.unpacked_folders.insert(
                            normalize_path(&folder),
                            RecompUnpackedFolderRecord {
                                folder: folder.clone(),
                                recomp_id: id.to_string(),
                                game_id: owner_id.clone(),
                                at,
                                state: RecompUnpackedFolderRecordState::Unpacked,
                            },
                        );
                    })
                    .await?;
                    Ok(())
                }
                .await;
                if let Err(err) = stored {
                    self.log().warn(format!(
                        "recomp: {id}: could not remember the unpacked folder ({})",
                        message(&err)
                    ));
                }
                None
            }
            UnpackResult::Failed { message } => Some(message),
        }
    }

    async fn start_reserved(
        &self,
        game: &Game,
        id: &str,
        rec: &InstalledRecomp,
        entry: &RecompEntry,
        name: &str,
        on_spawn: Option<OnSpawn>,
    ) -> anyhow::Result<RecompLaunchResult> {
        let game_id = game.id.clone();
        let st = self.state().await?;
        let setup_program = is_installer_record(entry, rec);
        let profile = self.profile_of(rec).await;
        let profile_program: Option<String> = profile
            .as_ref()
            .and_then(|p| p.start.as_ref())
            .and_then(|s| s.program.clone())
            .filter(|p| !p.is_empty());

        // The program is unclear (nobody named or confirmed it and several programs the release shipped could be
        // the game): the player picks it first, before game files or saves are touched; the pick is saved as
        // theirs, so later starts do not ask.
        if !setup_program
            && rec.exe_chosen.is_none()
            && program_of(rec, profile_program.as_deref()).source == RecompExecutableSource::Auto
        {
            let executables = list_executables(rec, entry, None).await;
            if exe_unclear(&executables, rec, setup_program) {
                self.log().info(format!(
                    "recomp: {id}: which program starts the game is unclear; asking the player"
                ));
                return Ok(RecompLaunchResult::ChooseExe {
                    recomp_id: id.to_string(),
                    executables,
                });
            }
        }

        // A setup program: run it (the user installs the game with it); there is nothing to track.
        if setup_program {
            let file = text(exe_full_path(rec, rec.exe.as_deref().unwrap_or("")));
            if !is_user_exe(rec) && !is_inside(&rec.dir, &file) {
                return Ok(failed(
                    RecompLaunchFailure::Failed,
                    tm("mainRecomp.launch.setupMissing"),
                ));
            }
            // A setup that takes the game unpacked: the player's disc image is unpacked where it looks first.
            let setup = unpacked_setup_for(id, Some(self.unpacked_setups())).cloned();
            let warning = match &setup {
                Some(setup) => self.prepare_setup_game(game, id, setup, name).await,
                None => None,
            };
            // PlayOut closed while the disc was being unpacked (the helper was stopped): do not start the setup as
            // it exits.
            if self.disposed() || self.controller.is_cancelled() {
                return Ok(failed(
                    RecompLaunchFailure::Failed,
                    tm("mainRecomp.launch.closing"),
                ));
            }
            let started = if extname(&file).to_lowercase() == ".msi" {
                self.spawn_detached(
                    "msiexec.exe",
                    &["/i".to_string(), file.clone()],
                    Path::new(&rec.dir),
                    IndexMap::new(),
                )
            } else {
                self.spawn_detached(&file, &[], Path::new(&rec.dir), IndexMap::new())
            };
            return Ok(match started {
                Ok(child) => {
                    // While it runs, the game folder it installs from is never offered for deletion.
                    self.m.lock().setup_running.insert(id.to_string());
                    let weak = self.weak.clone();
                    let setup_id = id.to_string();
                    detach(async move {
                        child.exited().await;
                        if let Some(me) = weak.upgrade() {
                            me.m.lock().setup_running.shift_remove(&setup_id);
                        }
                    });
                    self.log()
                        .info(format!("recomp: started the setup program of {id}: {file}"));
                    RecompLaunchResult::Ok {
                        warning: warning.filter(|w| !w.is_empty()),
                    }
                }
                Err(err) => failed(
                    RecompLaunchFailure::Failed,
                    t_main(
                        "mainRecomp.launch.couldNotStartFile",
                        Some(&translate_vars! {
                            "file" => basename(&file),
                            "error" => &err.message,
                        }),
                    ),
                ),
            });
        }

        // Game files: everything required must be there (or the page asks for it).
        let states = self.states_for(entry, Some(rec), Some(game)).await;
        let prep = prepare_launch(entry, rec, &states);
        if !prep.missing.is_empty() {
            return Ok(RecompLaunchResult::NeedsFiles { needs: states });
        }
        let picks: Vec<&GameFileState> = states
            .iter()
            .filter(|s| {
                s.path.as_deref().is_some_and(|p| !p.is_empty())
                    && s.source == Some(GameFileSource::Library)
                    && !rec.game_files.contains_key(&s.need.id)
            })
            .collect();
        if !picks.is_empty() {
            st_update(&st, |mm| {
                if let Some(r) = mm.installed.get_mut(id) {
                    for s in &picks {
                        r.game_files.insert(
                            s.need.id.clone(),
                            RecompGameFileChoice {
                                path: s.path.clone().unwrap_or_default(),
                                source: GameFileSource::Library,
                            },
                        );
                    }
                }
            })
            .await?;
        }

        // The save copy first: a conflict stops the start until the user picks.
        if rec.cloud.enabled {
            if let Some(conflict) = &rec.cloud.conflict {
                return Ok(RecompLaunchResult::SaveConflict {
                    conflict: conflict.clone(),
                });
            }
            let synced = match self.sync_now(id, SyncDirection::BeforePlay).await {
                Ok(synced) => Some(synced),
                Err(err) => {
                    self.log().warn(format!(
                        "recomp: {id} before-play sync failed ({})",
                        message(&err)
                    ));
                    None
                }
            };
            if let Some(conflict) = synced.and_then(|s| s.conflict) {
                self.changed(vec![id.to_string()]);
                return Ok(RecompLaunchResult::SaveConflict { conflict });
            }
        }

        let picked = program_of(rec, profile_program.as_deref());
        let source = picked.source;
        let Some(program) = picked.program.filter(|p| !p.is_empty()) else {
            return Ok(failed(
                RecompLaunchFailure::Failed,
                t_main(
                    "mainRecomp.launch.programNotFound",
                    Some(&translate_vars! { "name" => name, "dir" => &rec.dir }),
                ),
            ));
        };
        let file = text(exe_full_path(rec, &program));
        // The user's choice may be outside the install folder (a setup program put the game elsewhere): it must
        // still be an existing .exe. PlayOut's own pick must be inside the install folder.
        let chosen = source == RecompExecutableSource::User;
        if chosen && !is_exe_file(&file).await {
            return Ok(failed(
                RecompLaunchFailure::Failed,
                t_main(
                    "mainRecomp.launch.chosenGone",
                    Some(&translate_vars! { "file" => &file, "name" => name }),
                ),
            ));
        }
        if !chosen && (!is_inside(&rec.dir, &file) || !is_file(&file).await) {
            return Ok(failed(
                RecompLaunchFailure::Failed,
                t_main(
                    "mainRecomp.launch.exeMissing",
                    Some(&translate_vars! { "file" => basename(&file), "dir" => &rec.dir }),
                ),
            ));
        }
        // The developer's start arguments and environment go with the developer's program (not another one chosen).
        let dev_start = profile
            .as_ref()
            .and_then(|p| p.start.as_ref())
            .filter(|start| {
                !chosen
                    || start
                        .program
                        .as_deref()
                        .filter(|p| !p.is_empty())
                        .is_some_and(|p| {
                            normalize_path(exe_full_path(rec, p)) == normalize_path(&file)
                        })
            });
        // Every program inside the install folder (PlayOut's pick or the user's, even in a subfolder) runs there,
        // as recompilations always have: game files are placed relative to it. Only a chosen program outside it (a
        // setup program put the game elsewhere) runs in its own folder.
        let cwd: String = if is_inside(&rec.dir, &file) {
            rec.dir.clone()
        } else {
            dirname(&file)
        };

        if let Err(err) = apply_copies(&prep.copies, self.log()).await {
            return Ok(failed(
                RecompLaunchFailure::Failed,
                t_main(
                    "mainRecomp.launch.placeFilesFailed",
                    Some(&translate_vars! { "error" => message(&err) }),
                ),
            ));
        }

        // Saves nobody knows yet: look at the likely places before and after the session.
        let fresh = st_read(&st)
            .await?
            .installed
            .get(id)
            .cloned()
            .unwrap_or_else(|| rec.clone());
        let before: Option<SaveSnapshot> = if fresh.save_paths.is_empty() {
            Some(
                snapshot_save_candidates(
                    entry,
                    &fresh,
                    &self.save_ctx(&fresh).folders,
                    self.deps.documents.as_deref(),
                )
                .await,
            )
        } else {
            None
        };

        let mut args: Vec<String> = dev_start.and_then(|s| s.args.clone()).unwrap_or_default();
        args.extend(prep.args.iter().cloned());
        let mut env: IndexMap<String, String> =
            dev_start.and_then(|s| s.env.clone()).unwrap_or_default();
        for (key, value) in &prep.env {
            env.insert(key.clone(), value.clone());
        }
        let child = match self.spawn_detached(&file, &args, Path::new(&cwd), env) {
            Ok(child) => child,
            Err(err) => {
                return Ok(failed(
                    RecompLaunchFailure::Failed,
                    if err.code == "EACCES" {
                        t_main(
                            "mainRecomp.launch.needsAdmin",
                            Some(&translate_vars! { "file" => basename(&file) }),
                        )
                    } else {
                        t_main(
                            "mainRecomp.launch.couldNotStart",
                            Some(&translate_vars! { "name" => name, "error" => &err.message }),
                        )
                    },
                ));
            }
        };
        // Its end is seen whenever it comes (`ChildProcess::exited` answers at once for a program that has closed
        // already): the state writes below take a moment, and a program that closes during one of them must still
        // be seen closing, or the recompilation would count as running until PlayOut restarts (no update, no
        // uninstall, no start) and its after-play work would never happen.
        self.log().info(format!(
            "recomp: launching {} with {id}: {file} {} (cwd {cwd}{})",
            game.title,
            args.join(" "),
            if chosen { ", chosen by the user" } else { "" }
        ));
        // PlayOut's own pick started the game: it is confirmed, so files placed in the folder later (game files
        // copied into it, the player's own programs) never make UP ask which program starts it.
        if source == RecompExecutableSource::Auto && rec.exe_chosen.is_none() {
            let confirmed = st_update(&st, |mm| {
                if let Some(r) = mm.installed.get_mut(id) {
                    if r.exe == rec.exe {
                        confirm_exe(r);
                    }
                }
            })
            .await;
            if let Err(err) = confirmed {
                self.log().warn(format!(
                    "recomp: {id}: could not remember its program ({})",
                    message(&err)
                ));
            }
        }
        self.m
            .lock()
            .playing
            .insert(id.to_string(), game_id.clone());
        self.deps.launcher.track(game, child.clone(), None);
        if let Some(on_spawn) = on_spawn {
            on_spawn(child.clone());
        }
        // A successful start: the disc image question comes after the third start of the same program.
        let counted = st_update_with(&st, |mm| {
            let Some(r) = mm.installed.get_mut(id) else {
                return Ok(false);
            };
            let mut ask_image = count_start(r, &file, chosen);
            // The game's original arrived only lately (downloaded from a paired PC): asked after
            // STARTS_BEFORE_IMAGE_ASK starts with it.
            if let Some(left) = r.image_ask_after.filter(|n| *n > 0) {
                let left = left - 1;
                if left > 0 {
                    r.image_ask_after = Some(left);
                    ask_image = false;
                } else {
                    r.image_ask_after = None;
                }
            }
            Ok(ask_image)
        })
        .await;
        let ask_image = match counted {
            Ok((_, ask_image)) => ask_image,
            Err(err) => {
                self.log().warn(format!(
                    "recomp: {id}: could not count its start ({})",
                    message(&err)
                ));
                false
            }
        };
        if let Some(me) = self.arc() {
            // The end of the program is watched before its disc image is checked, as in the TypeScript (which listens
            // from the spawn on): a program that has closed by now is no longer `playing` when offer_images looks,
            // else its unpacked folder would count as in use ("the game is running") and not be asked about.
            {
                let me = me.clone();
                let id = id.to_string();
                detach(async move {
                    child.exited().await;
                    me.wait_for_session_end(&game_id).await;
                    me.m.lock().playing.shift_remove(&id);
                    me.after_play(&id, before).await;
                });
            }
            if ask_image {
                let id = id.to_string();
                let game = game.clone();
                detach(async move {
                    if let Err(err) = me.offer_images(&id, &game).await {
                        me.log().warn(format!(
                            "recomp: {id}: could not check its disc image ({})",
                            message(&err)
                        ));
                    }
                });
            }
        }
        Ok(RecompLaunchResult::Ok { warning: None })
    }
}
