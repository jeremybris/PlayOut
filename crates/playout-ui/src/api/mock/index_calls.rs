//! Part of the port of index.ts (see mod.rs): what the API methods do, without the delay of `mock=slow` (index_api.rs
//! adds it, so a method that calls another one waits once, as in the original).

use std::sync::{Arc, LazyLock};

use futures::future::join_all;
use parking_lot::Mutex;
use playout_shared::api::{
    AddManualGameInput, ApiError, ApiResult, ChooseFileOptions, CustomMediaKind,
    GenerateFoldersKind, GenerateFoldersResult, LaunchGameOptions, OpenFoldersOptions,
    OpenFoldersResult, RefreshMetadataOptions, RefreshMetadataResult, RunningGame,
};
use playout_shared::art_sources::missing_art_kinds;
use playout_shared::convert::{
    convert_pair, ConvertDirectionRequest, ConvertItem, ConvertItemState, ConvertMissing,
    ConvertNeed, ConvertRequest, ConvertStatus, ConvertTool,
};
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveProgress,
    EmulationMoveProgressPhase, EmulationMoveRequest, EmulationMoveRequestKind,
    EmulationMoveResult,
};
use playout_shared::launch_options::{
    chosen_option, game_with_option, play_choices, ChosenOptionOptions, LaunchContext,
};
use playout_shared::library_game::game_details;
use playout_shared::metadata_edit::{
    metadata_layers, with_metadata_edit, without_metadata_edit, MetadataEdit, MetadataEditField,
    MetadataLayers,
};
use playout_shared::parked_notices::ParkedNotice;
use playout_shared::platforms::{PC_PLATFORM, STORE_PLATFORMS};
use playout_shared::recomp::RecompLaunchResult;
use playout_shared::recomp_play::{recomp_achievements_for, RECOMP_ACHIEVEMENTS_SOURCE};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, AchievementsInfoPoints, AchievementsProvider, AppInfo,
    CredentialCheck, CredentialCheckStatus, CredentialService, EmulatorSetupProgress,
    EmulatorSetupProgressStage, EmulatorSetupStatus, EmulatorStatus, EmulatorsSettingsPatch, Game,
    GameDetails, GameInstallSize, GameInstallSizeHow, GameMetadata, GameMetadataAchievements,
    GameMetadataStatus, GameMetadataStorage, GameMetadataStorageHow, GameUserData,
    GameUserDataPatch, GameUserPatch, IgdbLoginStatus, ImportOwnedResult, ImportResult,
    InstallProgress, InstallQueueEntry, InstallQueueEntryState, InstallResult, LaunchError,
    LaunchErrorKind, LaunchOption, LaunchOptionSource, LaunchResult, LaunchSpec,
    LibraryChangedReason, LibraryGame, LocalDeleteOptions, LocalDeletePlan, LocalDeletePlanKind,
    LocalDeletePlanOpens, LocalDeletePlanUpdatesDlc, LocalDeleteResult, MetadataCandidate,
    ParkResumeState, PeerpartyOfflineNoticePayload, PerfSample, PlayOutEvent, PlaySession,
    PowerAction, PowerMode, Ps3UpdateResult, Ps3UpdateResultOutcome, RetroAchievementsStatus,
    RetroAchievementsStatusState, ScanResult, ScreenLibrarySnapshot, ServiceCredentials, Settings,
    SettingsPatch, SourceId, SourceStatus, SteamScreenshot, StorageDrive, StoreSourceId,
    SystemInfo, SystemStatus, TrackingSpec, UpdateState, UpdateStatus, WindowsSettingsPage,
};
use playout_shared::web_viewer::steam_workshop_unknown;
use regex::Regex;

use super::accounts::MOCK_DISPLAY_NAMES;
use super::art::file_url;
use super::data::{build_game, sort_title, Seed, ESDE_HOME, ROMS_ROOT, SOURCE_NAMES};
use super::fixtures::{
    folder_games, sample_achievements, sample_candidates, sample_recomp_achievements,
    scrape_for_title,
};
use super::index_jobs::{setup_targets, ScanTotals};
use super::index_queue::queue_entry;
use super::systems::{primary_emulator_for, system_infos};
use super::{
    describe_launch, full_view, has_custom_media, js_round, log, looks_rejected, media_kind,
    media_slot, mock_size_of, now, re, split_args, start, title_from_file, view, Mock, ALL_SOURCES,
    DIALOG_MS, GIB, MOCK_VERSION, SCAN_MS,
};
use crate::rt;

/// `game.user.titleOverride || game.title`.
fn title_of(game: &Game) -> String {
    game.user
        .title_override
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| game.title.clone())
}

fn unknown_game(id: &str) -> ApiError {
    ApiError::new(format!("Unknown game {id}"))
}

/// The first `count` characters (`text.slice(0, count)`), lower case.
fn start_lower(text: &str, count: usize) -> String {
    text.chars().take(count).collect::<String>().to_lowercase()
}

/// As the core: an empty title only removes the own title; it is never sent to the cloud.
fn sent_edit(edit: MetadataEdit) -> MetadataEdit {
    MetadataEdit {
        title: edit.title.filter(|title| !title.trim().is_empty()),
        ..edit
    }
}

/// `patch.user` over the game's user data: a null deletes the field, own art is merged per kind.
fn patch_user(user: &mut GameUserData, patch: GameUserDataPatch) {
    macro_rules! apply {
        ($($field:ident),+ $(,)?) => {
            $(if let Some(value) = patch.$field {
                user.$field = value;
            })+
        };
    }
    apply!(
        title_override,
        emulator_id,
        extra_args,
        launch,
        install_size,
        notes,
        performance,
        playlist,
        metadata_edits,
    );
    if let Some(preferred) = patch.preferred_copy {
        // Not preferred is no field at all.
        user.preferred_copy = preferred.filter(|preferred| *preferred);
    }
    match patch.custom_media {
        Some(Some(custom)) => user
            .custom_media
            .get_or_insert_with(Default::default)
            .extend(custom),
        Some(None) => user.custom_media = None,
        None => {}
    }
}

impl Mock {
    // --- library -------------------------------------------------------------

    pub(super) async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        Ok(ScreenLibrarySnapshot {
            games: self.all_games().iter().map(view).collect(),
            platforms: self.sorted_platforms(),
            generated_at: now(),
        })
    }

    pub(super) async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>> {
        Ok(self.game(id).as_ref().map(view))
    }

    pub(super) async fn get_game_details(&self, id: &str) -> ApiResult<Option<GameDetails>> {
        if id.starts_with("remote:") {
            return Ok(self.parts().streaming.metadata.details(id));
        }
        Ok(self.game(id).map(|game| game_details(&full_view(&game))))
    }

    pub(super) async fn get_metadata_layers(&self, id: &str) -> ApiResult<MetadataLayers> {
        // A paired host's game: the streaming mock keeps its edit (core: remote_edits).
        if id.starts_with("remote:") {
            let layers = self.parts().streaming.metadata.layers(id);
            return layers.ok_or_else(|| unknown_game(id));
        }
        Ok(metadata_layers(&self.require_game(id)?, None))
    }

    pub(super) async fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        let metadata_cloud = &self.parts().metadata_cloud;
        if id.starts_with("remote:") {
            let shown = self
                .parts()
                .streaming
                .metadata
                .set(id, &edit, clear)
                .ok_or_else(|| unknown_game(id))?;
            metadata_cloud.edited(&shown.title, Some(&sent_edit(edit)));
            return Ok(shown);
        }
        self.require_game(id)?;
        self.change_game(id, |game| {
            if let Some(clear) = clear.filter(|clear| !clear.is_empty()) {
                game.user = without_metadata_edit(&game.user, Some(clear));
            }
            game.user = with_metadata_edit(&game.user, &edit);
        });
        self.library_changed(LibraryChangedReason::Update, Some(vec![id.to_string()]));
        let shown = self.shown(id)?;
        metadata_cloud.edited(&shown.title, Some(&sent_edit(edit)));
        Ok(shown)
    }

    pub(super) async fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        if id.starts_with("remote:") {
            let shown = self.parts().streaming.metadata.clear(id, fields);
            return shown.ok_or_else(|| unknown_game(id));
        }
        self.require_game(id)?;
        self.change_game(id, |game| {
            game.user = without_metadata_edit(&game.user, fields);
        });
        self.library_changed(LibraryChangedReason::Update, Some(vec![id.to_string()]));
        self.shown(id)
    }

    pub(super) async fn update_game(
        &self,
        id: &str,
        patch: GameUserPatch,
    ) -> ApiResult<LibraryGame> {
        self.require_game(id)?;
        self.change_game(id, |game| {
            if let Some(favorite) = patch.favorite {
                // The user's own change: stamped for the favourites sync, as the core's update_game (by_user).
                if favorite != game.favorite {
                    game.favorite_at = Some(now());
                }
                game.favorite = favorite;
            }
            if let Some(hidden) = patch.hidden {
                game.hidden = hidden;
            }
            if let Some(completed) = patch.completed {
                game.completed = completed.then_some(true);
            }
            if let Some(user) = patch.user {
                patch_user(&mut game.user, user);
            }
        });
        self.library_changed(LibraryChangedReason::Update, Some(vec![id.to_string()]));
        self.shown(id)
    }

    pub(super) async fn remove_game(&self, id: &str) -> ApiResult<()> {
        if self.games.lock().shift_remove(id).is_none() {
            return Ok(());
        }
        {
            let mut state = self.state.lock();
            state.pending_scrape.remove(id);
            state.replaced_media.remove(id);
        }
        self.library_changed(LibraryChangedReason::Remove, Some(vec![id.to_string()]));
        Ok(())
    }

    /// "Delete from this PC": nothing on disk in the mock; ROMs and manual games leave the library, store games only
    /// get the store's (pretend) uninstall.
    pub(super) async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan> {
        let plan = |kind| LocalDeletePlan {
            game_id: id.to_string(),
            kind,
            reason: None,
            paths: Vec::new(),
            total_bytes: None,
            kept: None,
            store_name: None,
            folder: None,
            opens: None,
            updates_dlc: None,
        };
        let refused = |reason: String| {
            Ok(LocalDeletePlan {
                reason: Some(reason),
                ..plan(LocalDeletePlanKind::Refused)
            })
        };
        let Some(game) = self.game(id) else {
            return refused("This game is not in the library".to_string());
        };
        let title = &game.title;
        if !game.installed {
            return refused(format!("{title} is not installed on this PC"));
        }
        if self.running_game_id().as_deref() == Some(id) {
            return refused(format!("{title} is running. Quit it first."));
        }
        let queued = self.state.lock().queue.iter().any(|e| e.game_id == id);
        if queued {
            return refused(format!(
                "{title} is in the download queue. Remove it from the queue first."
            ));
        }
        // Kept for its recompilation (its disc image is already in the Recycle Bin): only the card is left (as the
        // core).
        if game.rom_removed.is_some() {
            return Ok(LocalDeletePlan {
                reason: Some(format!(
                    "The disc image of {title} is already in the Recycle Bin (it starts its recompilation)"
                )),
                ..plan(LocalDeletePlanKind::RemoveOnly)
            });
        }
        let total_bytes = game.install_size.as_ref().map(|size| size.bytes);
        if game.source == SourceId::Rom {
            let path = game
                .rom_path
                .clone()
                .unwrap_or_else(|| format!("C:\\Emulation\\roms\\{}", game.external_id));
            // The sample Switch game has an update and a DLC in Updates and DLC\Switch (core emulation/updates_dlc).
            let switch = matches!(
                &game.launch,
                LaunchSpec::Emulator { system_id, .. } if system_id == "switch"
            );
            return Ok(LocalDeletePlan {
                paths: vec![path],
                total_bytes,
                updates_dlc: switch.then(|| LocalDeletePlanUpdatesDlc {
                    paths: vec![
                        format!("C:\\Emulation\\Updates and DLC\\Switch\\{title} [Update v2.1.0][0100A96014FD0800].nsp"),
                        format!("C:\\Emulation\\Updates and DLC\\Switch\\{title} [DLC][0100A96014FD1001].nsp"),
                    ],
                    total_bytes: Some(812 * 1024 * 1024),
                }),
                ..plan(LocalDeletePlanKind::Files)
            });
        }
        let Some(store) = game.source.as_store() else {
            let exe_dir = || {
                let exe = game.exe_path.as_deref().unwrap_or_default();
                // Without a backslash there is nothing to cut.
                exe.rsplit_once('\\')
                    .map_or(exe, |(dir, _)| dir)
                    .to_string()
            };
            let dir = game.install_dir.clone().unwrap_or_else(exe_dir);
            return Ok(if dir.is_empty() {
                LocalDeletePlan {
                    reason: Some("The game has no install folder".to_string()),
                    ..plan(LocalDeletePlanKind::RemoveOnly)
                }
            } else {
                LocalDeletePlan {
                    paths: vec![dir],
                    total_bytes,
                    folder: Some(true),
                    ..plan(LocalDeletePlanKind::Files)
                }
            });
        };
        Ok(LocalDeletePlan {
            store_name: Some(STORE_PLATFORMS[&store].name.clone()),
            opens: (store == StoreSourceId::Xbox).then_some(LocalDeletePlanOpens::Settings),
            ..plan(LocalDeletePlanKind::Store)
        })
    }

    pub(super) async fn update_ps3_game(&self, game_id: &str) -> ApiResult<Ps3UpdateResult> {
        let ps3 = self.game(game_id).filter(|game| {
            matches!(&game.launch, LaunchSpec::Emulator { system_id, .. } if system_id == "ps3")
        });
        Ok(match ps3 {
            None => Ps3UpdateResult {
                outcome: Ps3UpdateResultOutcome::Failed,
                version: None,
                message: "That is not a PS3 game on this PC".to_string(),
            },
            Some(game) => Ps3UpdateResult {
                outcome: Ps3UpdateResultOutcome::UpToDate,
                version: Some("01.00".to_string()),
                message: format!("{} is up to date (01.00)", game.title),
            },
        })
    }

    pub(super) async fn delete_game_locally(
        &self,
        id: &str,
        options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        let plan = self.get_local_delete_plan(id).await?;
        let game = self.game(id).filter(|_| {
            !matches!(
                plan.kind,
                LocalDeletePlanKind::Refused | LocalDeletePlanKind::RemoveOnly
            )
        });
        let Some(game) = game else {
            return Ok(LocalDeleteResult {
                ok: false,
                kind: Some(plan.kind),
                message: plan
                    .reason
                    .unwrap_or_else(|| "Cannot delete this game".to_string()),
                removed: None,
            });
        };
        let title = game.title;
        if plan.kind == LocalDeletePlanKind::Store {
            return Ok(LocalDeleteResult {
                ok: true,
                kind: Some(LocalDeletePlanKind::Store),
                removed: Some(false),
                message: if plan.opens == Some(LocalDeletePlanOpens::Settings) {
                    format!("Windows Settings is open: uninstall {title} from Apps there")
                } else {
                    let store = plan.store_name.unwrap_or_default();
                    format!("{store} is uninstalling {title}")
                },
            });
        }
        self.remove_game(id).await?;
        let with_updates = options.is_some_and(|options| options.updates_dlc == Some(true))
            && plan.updates_dlc.is_some();
        Ok(LocalDeleteResult {
            ok: true,
            kind: Some(plan.kind),
            removed: Some(true),
            message: if with_updates {
                format!("Moved {title} and its updates and DLC to the Recycle Bin")
            } else {
                format!("Moved {title} to the Recycle Bin")
            },
        })
    }

    pub(super) async fn get_sessions(&self, game_id: &str) -> ApiResult<Vec<PlaySession>> {
        let state = self.state.lock();
        Ok(state
            .sessions
            .iter()
            .filter(|s| s.game_id == game_id)
            .cloned()
            .collect())
    }

    // --- sources / scanning ----------------------------------------------------

    pub(super) async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        Ok(self.source_statuses())
    }

    pub(super) async fn scan_sources(
        self: &Arc<Self>,
        ids: Option<&[SourceId]>,
    ) -> ApiResult<ScanResult> {
        let requested: Vec<SourceId> = {
            let state = self.state.lock();
            let sources = &state.settings.library.sources;
            ids.unwrap_or(ALL_SOURCES)
                .iter()
                .copied()
                .filter(|id| ALL_SOURCES.contains(id))
                .filter(|id| sources.get(id).is_none_or(|source| source.enabled))
                .collect()
        };
        let totals = Mutex::new(ScanTotals::default());
        join_all(
            requested
                .iter()
                .enumerate()
                .map(|(index, id)| self.scan_one(*id, index, index == 0, &totals)),
        )
        .await;
        let ScanTotals {
            mut result,
            new_ids,
        } = totals.into_inner();
        self.library_changed(LibraryChangedReason::Scan, None);
        if self.auto_scrape() {
            self.scrape_in_background(new_ids, false);
        }
        result.sources = self.source_statuses();
        let names: Vec<&str> = requested.iter().map(SourceId::as_str).collect();
        log(&format!(
            "scan of {}: +{} / {} updated",
            if names.is_empty() {
                "nothing".to_string()
            } else {
                names.join(", ")
            },
            result.added,
            result.updated
        ));
        Ok(result)
    }

    fn auto_scrape(&self) -> bool {
        self.state.lock().settings.scrapers.auto_scrape
    }

    pub(super) async fn generate_folders(
        self: &Arc<Self>,
        kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        rt::sleep_ms(DIALOG_MS).await;
        // Roughly the real counts: roms + 195 system folders; Emulation's folders with its roms.
        if kind == GenerateFoldersKind::Roms {
            return Ok(Some(GenerateFoldersResult {
                path: "D:\\Games\\roms".to_string(),
                created: 196,
                existing: 0,
            }));
        }
        // As the core: the generated Emulation folder is the one in use from now on.
        self.use_emulation_dir("D:\\Games\\Emulation");
        Ok(Some(GenerateFoldersResult {
            path: "D:\\Games\\Emulation".to_string(),
            created: 372,
            existing: 0,
        }))
    }

    /// Moving the Emulation folder: a pretend plan (12.3 GB on another drive) and a copy reported in a few steps.
    pub(super) async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        static EMULATION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[\\/]emulation$"));
        static PLAYOUT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[\\/]PlayOut([\\/]|$)"));
        rt::sleep_ms(DIALOG_MS).await;
        let from = self.mock_emulation_dir();
        let picked = request
            .picked
            .unwrap_or_else(|| "C:\\Users\\Player\\Documents".to_string());
        let to = if request.kind == EmulationMoveRequestKind::Default {
            "C:\\Users\\Player\\Documents\\Emulation".to_string()
        } else if EMULATION.is_match(&picked) {
            picked
        } else {
            format!("{}\\Emulation", picked.trim_end_matches(['\\', '/']))
        };
        let same = to.to_lowercase() == from.to_lowercase();
        let blocked = PLAYOUT.is_match(&to).then(|| {
            "The Emulation folder cannot be inside PlayOut's install folder: uninstalling or updating PlayOut would \
             delete it. Choose a folder outside it, such as Documents."
                .to_string()
        });
        Ok(EmulationMovePlan {
            blocked,
            same,
            has_content: !same,
            bytes: if same { 0 } else { move_bytes() },
            files: if same { 0 } else { MOVE_FILES },
            same_drive: start_lower(&from, 2) == start_lower(&to, 2),
            free_bytes: Some(210 * 1024 * 1024 * 1024),
            needed_bytes: move_bytes(),
            target_has_content: false,
            target_is_emulation: false,
            from,
            to,
        })
    }

    pub(super) async fn start_emulation_move(
        self: &Arc<Self>,
        to: &str,
        mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        let bytes_total = move_bytes();
        if mode != EmulationMoveMode::Switch {
            for i in 1..=5 {
                rt::sleep_ms(400).await;
                self.emitter
                    .emit(PlayOutEvent::EmulationMoveProgress(EmulationMoveProgress {
                        phase: EmulationMoveProgressPhase::Copying,
                        bytes_done: bytes_total * i / 5,
                        files_done: js_round((MOVE_FILES * i) as f64 / 5.0) as i64,
                        current: Some("saves\\pcsx2\\memcards\\Mcd001.ps2".to_string()),
                        bytes_total,
                        files_total: MOVE_FILES,
                    }));
            }
        }
        self.use_emulation_dir(to);
        self.emitter
            .emit(PlayOutEvent::EmulationMoveProgress(EmulationMoveProgress {
                phase: EmulationMoveProgressPhase::Done,
                bytes_done: 0,
                bytes_total: 0,
                files_done: 0,
                files_total: 0,
                current: None,
            }));
        Ok(EmulationMoveResult {
            dir: to.to_string(),
            moved: mode != EmulationMoveMode::Switch,
            left_in_old: 0,
            kept_older: 0,
        })
    }

    pub(super) async fn cancel_emulation_move(&self) -> ApiResult<()> {
        rt::sleep_ms(0).await;
        Ok(())
    }

    pub(super) async fn get_emulation_folder_offer(
        &self,
    ) -> ApiResult<Option<EmulationFolderOffer>> {
        Ok(None)
    }

    pub(super) async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        rt::sleep_ms(0).await;
        Ok(())
    }

    // The main window's parking (core's window_park): there is no main window to park here.
    pub(super) async fn set_park_hold(&self, _hold: bool) -> ApiResult<()> {
        rt::sleep_ms(0).await;
        Ok(())
    }

    pub(super) async fn set_park_resume_state(&self, _state: ParkResumeState) -> ApiResult<()> {
        rt::sleep_ms(0).await;
        Ok(())
    }

    pub(super) async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        Ok(None)
    }

    pub(super) async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        Ok(Vec::new())
    }

    pub(super) async fn add_manual_game(
        self: &Arc<Self>,
        input: AddManualGameInput,
    ) -> ApiResult<LibraryGame> {
        let exe_path = input.exe_path.trim();
        if exe_path.is_empty() {
            return Err(ApiError::new("An executable path is required."));
        }
        let external_id = exe_path.to_lowercase().replace('\\', "/");
        let existing = self
            .games
            .lock()
            .values()
            .find(|g| g.source == SourceId::Manual && g.external_id == external_id)
            .cloned();
        if let Some(existing) = existing {
            return Ok(view(&existing));
        }
        let (dir, file) = exe_path
            .rfind(['\\', '/'])
            .map_or((exe_path, ""), |at| (&exe_path[..at], &exe_path[at + 1..]));
        let trimmed = |text: &Option<String>| {
            let text = text.as_deref().unwrap_or_default().trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        let title = trimmed(&input.title).unwrap_or_else(|| title_from_file(file));
        let game = build_game(Seed {
            source: SourceId::Manual,
            external_id,
            platform_id: PC_PLATFORM.id.clone(),
            title: title.clone(),
            install_dir: Some(dir.to_string()),
            exe_path: Some(exe_path.to_string()),
            launch: LaunchSpec::Exec {
                file: exe_path.to_string(),
                args: input.args.as_deref().map(split_args).unwrap_or_default(),
                cwd: Some(trimmed(&input.cwd).unwrap_or_else(|| dir.to_string())),
            },
            tracking: TrackingSpec::Spawned,
            playtime: 0,
            play_count: 0,
            added: 0.0,
            metadata_status: Some(GameMetadataStatus::None),
            ..Default::default()
        });
        let game = self.add_game(game, scrape_for_title(&title));
        self.library_changed(LibraryChangedReason::Scan, Some(vec![game.id.clone()]));
        if self.auto_scrape() {
            self.scrape_in_background(vec![game.id.clone()], false);
        }
        self.shown(&game.id)
    }

    pub(super) async fn add_games_from_folder(
        self: &Arc<Self>,
        folder: &str,
    ) -> ApiResult<Vec<LibraryGame>> {
        rt::sleep_ms((SCAN_MS * 0.4) as u64).await;
        let known: Vec<String> = self
            .games
            .lock()
            .values()
            .filter(|g| g.source == SourceId::Manual)
            .map(|g| g.external_id.clone())
            .collect();
        let added: Vec<String> = folder_games(folder)
            .into_iter()
            .filter(|g| !known.contains(&g.external_id))
            .map(|g| {
                let scrape = scrape_for_title(&g.title);
                self.add_game(g, scrape).id
            })
            .collect();
        if added.is_empty() {
            return Ok(Vec::new());
        }
        self.library_changed(LibraryChangedReason::Scan, Some(added.clone()));
        if self.auto_scrape() {
            self.scrape_in_background(added.clone(), false);
        }
        added.iter().map(|id| self.shown(id)).collect()
    }

    // --- store accounts / installs (ARCHITECTURE.md §4.8) -----------------------

    pub(super) async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        Ok(self.account_list())
    }

    pub(super) async fn sign_in(
        self: &Arc<Self>,
        source: StoreSourceId,
    ) -> ApiResult<AccountStatus> {
        let name = SOURCE_NAMES[&SourceId::from(source)];
        let account = self.require_account(source)?;
        if !account.supported {
            return Err(ApiError::new(
                account
                    .reason
                    .unwrap_or_else(|| format!("{name} sign-in is not supported")),
            ));
        }
        // The sign-in window: the user types there, then it closes and the owned import starts in the background.
        rt::sleep_ms(DIALOG_MS).await;
        let display_name = MOCK_DISPLAY_NAMES.get(&source).map(|name| name.to_string());
        self.change_account(source, |account| {
            account.signed_in = true;
            account.display_name = display_name.clone();
            account.error = None;
        })?;
        self.emit_accounts();
        log(&format!(
            "signed in to {name} as {}",
            display_name.unwrap_or_default()
        ));
        self.import_in_background(source);
        // The import has begun, so the account already says it is importing, as in the original.
        self.require_account(source)
    }

    pub(super) async fn sign_out(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.require_account(source)?;
        self.change_account(source, |account| {
            account.signed_in = false;
            account.display_name = None;
            account.last_import_at = None;
            account.last_import_count = None;
            account.error = None;
        })?;
        self.forget_owned(source);
        self.emit_accounts();
        log(&format!(
            "signed out of {}",
            SOURCE_NAMES[&SourceId::from(source)]
        ));
        self.require_account(source)
    }

    pub(super) async fn import_owned(
        &self,
        sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        let requested: Vec<StoreSourceId> = {
            let state = self.state.lock();
            let all: Vec<StoreSourceId> = state.accounts.keys().copied().collect();
            sources
                .unwrap_or(&all)
                .iter()
                .copied()
                .filter(|id| {
                    let account = state.accounts.get(id);
                    account.is_some_and(|account| account.signed_in && account.supported)
                })
                .collect()
        };
        let results = join_all(requested.into_iter().map(|id| self.import_one(id))).await;
        Ok(ImportOwnedResult {
            sources: results.into_iter().collect::<ApiResult<_>>()?,
        })
    }

    pub(super) async fn install_game(self: &Arc<Self>, id: &str) -> ApiResult<InstallResult> {
        let game = self.require_game(id)?;
        let title = title_of(&game);
        let refused = |error: String| {
            Ok(InstallResult {
                ok: false,
                error: Some(error),
                queued: None,
            })
        };
        if game.installed {
            return refused(format!("{title} is already installed."));
        }
        if matches!(game.source, SourceId::Manual | SourceId::Rom) {
            return refused(format!(
                "{title} has no store client that could install it."
            ));
        }
        if !self.clients[&game.source].installed {
            return refused(format!(
                "{} is not installed. Install the client, then try again.",
                SOURCE_NAMES[&game.source]
            ));
        }
        // One game downloads at a time: another one waits its turn (the one active now is handed over again).
        let active = self.active_entry();
        if let Some(active) = active.as_ref().filter(|active| active.game_id != id) {
            let place = || {
                let state = self.state.lock();
                state.queue.iter().position(|e| e.game_id == id)
            };
            if place().is_none() {
                let entry = queue_entry(&game, InstallQueueEntryState::Waiting);
                self.state.lock().queue.push(entry);
                self.emit_queue();
                log(&format!("install {title}: queued behind {}", active.title));
            }
            return Ok(InstallResult {
                ok: true,
                error: None,
                // findIndex: -1 when a listener took it out again meanwhile.
                queued: Some(place().map_or(-1, |index| index as i64)),
            });
        }
        if active.is_none() {
            let entry = queue_entry(&game, InstallQueueEntryState::Active);
            self.state.lock().queue = vec![entry];
            self.emit_queue();
        }
        log(&format!(
            "install {title}: {}",
            describe_launch(&game.launch)
        ));
        let percent = {
            let state = self.state.lock();
            let tracked = state.installs.get(id);
            tracked.and_then(|t| t.progress.percent).unwrap_or(0.0)
        };
        self.start_install(&game, percent, 0);
        Ok(InstallResult {
            ok: true,
            error: None,
            queued: None,
        })
    }

    pub(super) async fn cancel_install_tracking(self: &Arc<Self>, id: &str) -> ApiResult<()> {
        self.remove_from_queue(id);
        Ok(())
    }

    pub(super) async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        let state = self.state.lock();
        Ok(state
            .installs
            .values()
            .map(|t| t.progress.clone())
            .collect())
    }

    pub(super) async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        Ok(self.state.lock().queue.clone())
    }

    pub(super) async fn remove_from_install_queue(
        self: &Arc<Self>,
        game_id: &str,
    ) -> ApiResult<()> {
        self.remove_from_queue(game_id);
        Ok(())
    }

    pub(super) async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()> {
        let moved = {
            let mut state = self.state.lock();
            let queue = &mut state.queue;
            let waiting = |queue: &[InstallQueueEntry], index: usize| {
                queue
                    .get(index)
                    .is_some_and(|e| e.state == InstallQueueEntryState::Waiting)
            };
            let index = queue.iter().position(|e| e.game_id == game_id);
            let target =
                index.and_then(|index| usize::try_from(index as i64 + i64::from(delta)).ok());
            // Waiting entries only, and never ahead of the active one.
            match (index, target) {
                (Some(index), Some(target)) if waiting(queue, index) && waiting(queue, target) => {
                    queue.swap(index, target);
                    true
                }
                _ => false,
            }
        };
        if moved {
            self.emit_queue();
        }
        Ok(())
    }

    pub(super) async fn pause_install(self: &Arc<Self>, game_id: Option<&str>) -> ApiResult<()> {
        match game_id {
            Some(game_id) => self.pause_entry(game_id),
            None => {
                // Pause all: the waiting games first, so pausing the active one starts none of them.
                let waiting: Vec<String> = self
                    .state
                    .lock()
                    .queue
                    .iter()
                    .filter(|e| e.state == InstallQueueEntryState::Waiting)
                    .map(|e| e.game_id.clone())
                    .collect();
                for id in waiting {
                    self.pause_entry(&id);
                }
                if let Some(active) = self.active_entry() {
                    self.pause_entry(&active.game_id);
                }
            }
        }
        self.emit_queue();
        Ok(())
    }

    pub(super) async fn resume_install(self: &Arc<Self>, game_id: Option<&str>) -> ApiResult<()> {
        // In queue order: with nothing active, the first one resumed starts.
        let ids: Vec<String> = match game_id {
            Some(game_id) => vec![game_id.to_string()],
            None => {
                let state = self.state.lock();
                state.queue.iter().map(|e| e.game_id.clone()).collect()
            }
        };
        for id in ids {
            self.resume_entry(&id);
        }
        self.emit_queue();
        Ok(())
    }

    // ROM downloads from another PC wait their turn in the install queue, as the core's do; cancelling one is taking
    // it out of the queue (a waiting one just leaves).

    pub(super) async fn download_remote_rom(self: &Arc<Self>, game_id: &str) -> ApiResult<()> {
        self.queue_rom_download(game_id)
    }

    pub(super) async fn cancel_remote_rom_download(
        self: &Arc<Self>,
        game_id: &str,
    ) -> ApiResult<()> {
        self.remove_from_queue(game_id);
        Ok(())
    }

    // --- emulation -------------------------------------------------------------

    pub(super) async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        Ok(system_infos(
            &self.game_counts_by_platform(),
            &self.emulators(),
        ))
    }

    pub(super) async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        Ok(self.emulators())
    }

    pub(super) async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        Ok(self.setup_status())
    }

    pub(super) async fn setup_emulators(
        self: &Arc<Self>,
        ids: Option<&[String]>,
    ) -> ApiResult<EmulatorSetupStatus> {
        let targets = {
            let mut state = self.state.lock();
            let mut targets = Vec::new();
            if state.setup_progress.total == 0 {
                targets = setup_targets();
                targets.retain(|e| {
                    !state.setup_installed.contains(&e.id)
                        && ids.is_none_or(|ids| ids.contains(&e.id))
                });
            }
            if !targets.is_empty() {
                state
                    .setup_running
                    .extend(targets.iter().map(|e| e.id.clone()));
                state.setup_progress = EmulatorSetupProgress {
                    done: 0,
                    total: targets.len() as i64,
                    stage: Some(EmulatorSetupProgressStage::Runtimes),
                    ..Default::default()
                };
            }
            targets
        };
        if !targets.is_empty() {
            start(self.clone().run_setup(targets));
        }
        Ok(self.setup_status())
    }

    pub(super) async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        let busy = {
            let mut state = self.state.lock();
            let busy = state.setup_progress.total > 0;
            if !busy {
                state.setup_progress = EmulatorSetupProgress {
                    done: 0,
                    total: 1,
                    stage: Some(EmulatorSetupProgressStage::Updates),
                    ..Default::default()
                };
            }
            busy
        };
        if !busy {
            // Like the core: returns when the run has ended, with its report.
            self.run_update().await;
        }
        Ok(self.setup_status())
    }

    pub(super) async fn set_emulator_path(
        self: &Arc<Self>,
        emulator_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        let mut overrides = self.settings().emulators.overrides;
        match path.filter(|path| !path.is_empty()) {
            Some(path) => {
                overrides.insert(emulator_id.to_string(), path.to_string());
            }
            None => {
                overrides.shift_remove(emulator_id);
            }
        }
        self.apply_settings(&SettingsPatch {
            emulators: Some(EmulatorsSettingsPatch {
                overrides: Some(overrides),
                ..Default::default()
            }),
            ..Default::default()
        });
        Ok(self.emulators())
    }

    pub(super) async fn import_esde(&self) -> ApiResult<ImportResult> {
        static FOLDERS: LazyLock<Regex> = LazyLock::new(|| re(r"^.*/"));
        static EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.[^.]+$"));
        rt::sleep_ms((SCAN_MS * 0.6) as u64).await;
        let home = self
            .settings()
            .library
            .esde_home
            .or_else(|| (!self.flags.empty).then(|| ESDE_HOME.to_string()))
            .filter(|home| !home.is_empty());
        let Some(home) = home else {
            return Ok(ImportResult {
                games_updated: 0,
                media_copied: 0,
                message: Some(
                    "No ES-DE installation found (set the ES-DE folder in Settings → Library)."
                        .to_string(),
                ),
            });
        };
        let mut roms: Vec<String> = Vec::new();
        let mut media_copied = 0;
        for g in self
            .games
            .lock()
            .values_mut()
            .filter(|g| g.source == SourceId::Rom)
        {
            let file = FOLDERS.replace(&g.external_id, "");
            let gamelist_name = EXTENSION.replace(&file, "").into_owned();
            g.metadata
                .sources
                .get_or_insert_with(Default::default)
                .insert("esde".to_string(), gamelist_name);
            g.metadata.updated_at = Some(now());
            g.metadata_status = GameMetadataStatus::Done;
            if g.media.cover.as_deref().is_some_and(|c| !c.is_empty()) {
                media_copied += 1;
            }
            roms.push(g.id.clone());
        }
        {
            let mut state = self.state.lock();
            for id in &roms {
                state.pending_scrape.remove(id);
            }
        }
        let games_updated = roms.len() as i64;
        if !roms.is_empty() {
            self.library_changed(LibraryChangedReason::Import, Some(roms));
        }
        Ok(ImportResult {
            games_updated,
            media_copied,
            message: Some(format!("Imported from {home}")),
        })
    }

    // --- launching -------------------------------------------------------------

    pub(super) async fn launch_game(
        self: &Arc<Self>,
        id: &str,
        options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        let LaunchGameOptions {
            emulator_id: asked_emulator,
            launch_option_id,
        } = options.unwrap_or_default();
        let game = self.require_game(id)?;
        let title = title_of(&game);
        let failed = |kind: LaunchErrorKind, message: String| {
            let error = LaunchError {
                kind,
                message,
                emulator_id: None,
                core_file: None,
            };
            Ok(self.launch_failed(id, error, None))
        };
        if !game.installed {
            return failed(
                LaunchErrorKind::FileMissing,
                format!("{title} is not installed."),
            );
        }
        if let Some(refusal) = self.still_running() {
            return failed(LaunchErrorKind::Failed, refusal);
        }
        // Its disc image went to the Recycle Bin for its recompilation: Play starts the recompilation (as the core).
        if let Some(removed) = &game.rom_removed {
            let recomp = &self.parts().recomp.api;
            return match recomp.launch_recomp(id, Some(&removed.recomp_id)).await? {
                RecompLaunchResult::Ok { .. } => {
                    let last_played = self.game(id).and_then(|game| game.last_played);
                    Ok(LaunchResult {
                        ok: true,
                        error: None,
                        started_at: Some(last_played.unwrap_or_else(now)),
                    })
                }
                RecompLaunchResult::Failed { message, .. } => {
                    failed(LaunchErrorKind::Failed, message)
                }
                _ => failed(
                    LaunchErrorKind::Failed,
                    "Open the Recompilation page to start it.".to_string(),
                ),
            };
        }
        let through_emulator = asked_emulator.as_deref().is_some_and(|id| !id.is_empty());
        let mut run = game.clone();
        if let LaunchSpec::Emulator { system_id, .. } = &game.launch {
            let wanted = asked_emulator
                .or_else(|| game.user.emulator_id.clone())
                .or_else(|| {
                    let state = self.state.lock();
                    state.settings.emulators.preferred.get(system_id).cloned()
                });
            let Some(choice) = primary_emulator_for(system_id, wanted.as_deref()) else {
                return failed(
                    LaunchErrorKind::Failed,
                    format!("No emulator is configured for {system_id}."),
                );
            };
            let status = self
                .emulators()
                .into_iter()
                .find(|e| e.id == choice.emulator_id);
            let found = status
                .as_ref()
                .and_then(|status| status.path.as_deref())
                .is_some_and(|path| !path.is_empty());
            if !found {
                let name = status.map_or_else(|| choice.emulator_id.clone(), |status| status.name);
                let error = LaunchError {
                    kind: LaunchErrorKind::EmulatorMissing,
                    message: format!(
                        "{name} was not found. Install it or set its location in Settings → Emulators."
                    ),
                    emulator_id: Some(choice.emulator_id),
                    core_file: None,
                };
                return Ok(self.launch_failed(id, error, None));
            }
        } else if !through_emulator {
            // Launch options (as the core's launcher): the one asked for, else the remembered choice, else the
            // default.
            let ask = ChosenOptionOptions {
                launch_option_id: launch_option_id.clone(),
            };
            let Ok(chosen) = chosen_option(&game, &ask) else {
                return failed(
                    LaunchErrorKind::Failed,
                    format!("{title} cannot be started that way any more: the launch option is gone. Choose another in the Play menu."),
                );
            };
            run = game_with_option(&game, &chosen, LaunchContext { streamed: false });
            if !chosen.is_play {
                log(&format!(
                    "starting tool {} of {title}: {}",
                    chosen.name.as_deref().unwrap_or(&chosen.id),
                    describe_launch(&run.launch)
                ));
                return Ok(LaunchResult {
                    ok: true,
                    error: None,
                    started_at: None,
                });
            }
        }
        if self.parts().pc_saves.blocks_launch(id) {
            let error = LaunchError {
                kind: LaunchErrorKind::SaveConflict,
                message: format!("The saves of {title} changed on this PC and in the Emulation folder since they were last copied. Choose which to keep."),
                emulator_id: None,
                core_file: None,
            };
            return Ok(self.launch_failed(id, error, launch_option_id));
        }
        log(&format!("launch {title}: {}", describe_launch(&run.launch)));
        let started_at = self.begin_session(id);
        // Offline Mode (as the core's launch_game): through PeerParty, or normally with a notice saying why.
        let emulated = matches!(game.launch, LaunchSpec::Emulator { .. });
        if self.settings().library.offline_mode && !emulated && !through_emulator {
            let game = self.game(id).unwrap_or(game);
            let notice = self.parts().peer_party.started_with_offline_mode(&game);
            if let Some(message) = notice.filter(|notice| !notice.is_empty()) {
                self.emitter.emit(PlayOutEvent::PeerpartyOfflineNotice(
                    PeerpartyOfflineNoticePayload {
                        game_id: id.to_string(),
                        title,
                        message,
                    },
                ));
            }
        }
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: Some(started_at),
        })
    }

    pub(super) async fn set_launch_default(
        &self,
        id: &str,
        option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        let game = self.require_game(id)?;
        let mut launch = game.user.launch.clone().unwrap_or_default();
        match option_id {
            None => {
                launch.default_id = None;
                launch.always_ask = Some(true);
            }
            Some(option_id) => {
                if !play_choices(&game).iter().any(|o| o.id == option_id) {
                    return Err(ApiError::new(format!(
                        "{} has no launch option {option_id}.",
                        game.title
                    )));
                }
                launch.default_id = Some(option_id.to_string());
                launch.always_ask = None;
            }
        }
        self.change_game(id, |game| game.user.launch = Some(launch));
        self.library_changed(LibraryChangedReason::Update, Some(vec![id.to_string()]));
        self.shown(id)
    }

    pub(super) async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame> {
        let game = self.require_game(id)?;
        let dir = game
            .install_dir
            .clone()
            .filter(|dir| game.source == SourceId::Manual && !dir.is_empty());
        let Some(dir) = dir else {
            return Ok(view(&game));
        };
        self.change_game(id, |game| {
            let mut options = game.launch_options.take().unwrap_or_default();
            options.retain(|o| o.source == LaunchOptionSource::Store);
            options.extend(
                (0_u64..)
                    .zip(["Launcher", "Config"])
                    .map(|(i, stem)| LaunchOption {
                        id: format!("scan:{:010x}", 0xa1_b2c3_d4e5 + i),
                        name: stem.to_string(),
                        spec: LaunchSpec::Exec {
                            file: format!("{dir}\\{stem}.exe"),
                            args: Vec::new(),
                            cwd: Some(dir.clone()),
                        },
                        is_play: true,
                        source: LaunchOptionSource::Scan,
                        exe_path: None,
                        suggested: Some(true),
                    }),
            );
            game.launch_options = Some(options);
        });
        self.library_changed(LibraryChangedReason::Update, Some(vec![id.to_string()]));
        self.shown(id)
    }

    pub(super) async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        let state = self.state.lock();
        Ok(state.running.as_ref().map(|running| RunningGame {
            game_id: running.game_id.clone(),
            started_at: running.started_at.clone(),
        }))
    }

    // --- metadata --------------------------------------------------------------

    pub(super) async fn refresh_metadata(
        self: &Arc<Self>,
        ids: Option<&[String]>,
        options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        let force = options.is_some_and(|options| options.force == Some(true));
        let targets: Vec<String> = match ids {
            Some(ids) => ids.to_vec(),
            None => self
                .games
                .lock()
                .values()
                // Like the core's missing targets: a paired host's game is never queued by "Refresh missing".
                .filter(|g| {
                    force || (g.remote.is_none() && g.metadata_status != GameMetadataStatus::Done)
                })
                .map(|g| g.id.clone())
                .collect(),
        };
        let queued = targets.len();
        self.scrape_in_background(targets, force);
        // "Refresh missing" also looks for the missing art of matched games (no art source in the mock: nothing
        // lands).
        let art_only = if ids.is_some() || force {
            0
        } else {
            self.games
                .lock()
                .values()
                .filter(|g| {
                    g.remote.is_none()
                        && g.metadata_status == GameMetadataStatus::Done
                        && !missing_art_kinds(g).is_empty()
                })
                .count()
        };
        Ok(RefreshMetadataResult {
            queued: (queued + art_only) as u32,
        })
    }

    pub(super) async fn search_metadata(
        &self,
        game_id: &str,
        query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        Ok(sample_candidates(&self.require_game(game_id)?, query))
    }

    pub(super) async fn apply_metadata(
        &self,
        game_id: &str,
        candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        self.require_game(game_id)?;
        self.change_game(game_id, |game| {
            game.sort_title = sort_title(&candidate.title);
            game.title = candidate.title;
            // Same semantics as the core: the chosen match replaces the previous match's source ids, and art the
            // chosen candidate does not supply is dropped unless it is the user's own custom art.
            game.metadata.sources = Some(
                [(candidate.scraper.to_string(), candidate.external_id)]
                    .into_iter()
                    .collect(),
            );
            game.metadata.updated_at = Some(now());
            if let Some(date) = candidate.release_date.filter(|date| !date.is_empty()) {
                game.metadata.release_date = Some(date);
            }
            for (kind, found) in [
                (CustomMediaKind::Cover, candidate.cover),
                (CustomMediaKind::Hero, None),
                (CustomMediaKind::Logo, None),
                (CustomMediaKind::Icon, None),
            ] {
                if !has_custom_media(game, kind) {
                    *media_slot(game, kind) = found.filter(|url| !url.is_empty());
                }
            }
            game.media.screenshots = None;
            game.media.video = None;
            game.metadata_status = GameMetadataStatus::Done;
        });
        self.state.lock().pending_scrape.remove(game_id);
        self.library_changed(
            LibraryChangedReason::Metadata,
            Some(vec![game_id.to_string()]),
        );
        self.shown(game_id)
    }

    pub(super) async fn get_achievements(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<AchievementsInfo>> {
        let from_retroachievements = |info: AchievementsInfo| AchievementsInfo {
            provider: Some(AchievementsProvider::Retroachievements),
            url: Some("https://retroachievements.org/game/1".to_string()),
            ..info
        };
        // A host-only game: its host's list (core's streaming achievements), from the counts its offer carries.
        if game_id.starts_with("remote:") {
            let library = self.parts().streaming.api.get_remote_library().await?;
            let Some(mut shown) = library.games.into_iter().find(|g| g.id == game_id) else {
                return Ok(None);
            };
            // A host's ROM file: this PC's own RetroAchievements account reads it first (core's achievements), here a
            // sample game of 24 achievements while the mock account is signed in.
            if shown.source == SourceId::Rom
                && shown.remote.as_ref().is_some_and(|r| r.downloadable)
                && self.retro_status().state == RetroAchievementsStatusState::SignedIn
            {
                shown
                    .metadata
                    .achievements
                    .get_or_insert_with(|| GameMetadataAchievements {
                        unlocked: 3,
                        total: 24,
                        updated_at: now(),
                    });
                return Ok(sample_achievements(&shown, &[]).map(from_retroachievements));
            }
            return Ok(sample_achievements(&shown, &[]));
        }
        let Some(game) = self.game(game_id) else {
            return Ok(None);
        };
        // A recompilation whose achievements the core reads (Burnout Revenge's Xerenge): its own list; the counts land
        // on the card as the core's do.
        if let Some(recomp_id) = recomp_achievements_for(&game) {
            let info = sample_recomp_achievements(&game);
            let before = game.metadata.achievements.as_ref();
            if before.map(|a| (a.unlocked, a.total)) != Some((info.unlocked, info.total)) {
                self.change_game(game_id, |game| {
                    game.metadata.achievements = Some(GameMetadataAchievements {
                        unlocked: info.unlocked,
                        total: info.total,
                        updated_at: now(),
                    });
                    game.metadata
                        .sources
                        .get_or_insert_with(Default::default)
                        .insert(RECOMP_ACHIEVEMENTS_SOURCE.to_string(), recomp_id);
                });
                self.library_changed(
                    LibraryChangedReason::Metadata,
                    Some(vec![game_id.to_string()]),
                );
            }
            return Ok(Some(info));
        }
        let sessions = self.state.lock().sessions.clone();
        // The service each list comes from, as the core names it (the header shows it, with a link where there is one).
        let Some(mut info) = sample_achievements(&game, &sessions) else {
            return Ok(None);
        };
        Ok(Some(match game.source {
            SourceId::Rom => from_retroachievements(info),
            SourceId::Epic => {
                // Epic's list (core's epic): XP as points (each row's too), hidden rows hidden until unlocked, a link
                // to the store page when the game has one.
                for row in &mut info.list {
                    row.points = Some(if row.hidden == Some(true) { 50 } else { 20 });
                }
                let store = game
                    .metadata
                    .links
                    .and_then(|links| links.store)
                    .filter(|url| url.starts_with("https://store.epicgames.com/"));
                AchievementsInfo {
                    provider: Some(AchievementsProvider::Epic),
                    points: Some(AchievementsInfoPoints {
                        earned: info.unlocked * 20,
                        total: info.total * 20,
                    }),
                    url: store.or(info.url),
                    ..info
                }
            }
            source => AchievementsInfo {
                provider: Some(if source == SourceId::Gog {
                    AchievementsProvider::Gog
                } else {
                    AchievementsProvider::Steam
                }),
                ..info
            },
        }))
    }

    pub(super) async fn get_steam_screenshots(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        // The sample Steam games' store screenshots (their media.screenshots are Steam's 1920x1080 ones).
        let Some(game) = self
            .game(game_id)
            .filter(|game| game.source == SourceId::Steam)
        else {
            return Ok(None);
        };
        rt::sleep_ms(300).await;
        let screenshots = self.game(game_id).unwrap_or(game).media.screenshots;
        Ok(Some(
            screenshots
                .unwrap_or_default()
                .into_iter()
                .map(|url| SteamScreenshot {
                    thumbnail: url.clone(),
                    full: url,
                    local: None,
                    missing: None,
                    failures: None,
                })
                .collect(),
        ))
    }

    pub(super) async fn refresh_live_players(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<LibraryGame>> {
        // The mock's numbers are fixed (data.rs): the game as it is.
        self.get_game(game_id).await
    }

    pub(super) async fn refresh_active_players(&self) -> ApiResult<()> {
        // The mock's numbers are fixed (data.rs): nothing to read.
        Ok(())
    }

    pub(super) async fn refresh_hltb_times(self: &Arc<Self>) -> ApiResult<()> {
        self.hltb_run().await;
        Ok(())
    }

    pub(super) async fn stop_hltb_times(&self) -> ApiResult<()> {
        self.state.lock().hltb_generation += 1;
        Ok(())
    }

    pub(super) async fn refresh_install_size(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<LibraryGame>> {
        // Sizes derived from the id, so every game keeps the same one: 0.5-80 GB installed, an estimate otherwise.
        let bytes = mock_size_of(game_id);
        Ok(self.change_game(game_id, |game| {
            if game.installed && game.install_size.is_none() {
                game.install_size = Some(GameInstallSize {
                    bytes,
                    how: GameInstallSizeHow::Folder,
                    path: game.install_dir.clone(),
                    measured_at: now(),
                    unmeasurable: None,
                });
            } else if !game.installed
                && game.metadata.storage.is_none()
                && game.source != SourceId::Rom
            {
                game.metadata.storage = Some(GameMetadataStorage {
                    bytes: Some(bytes),
                    // Steam's own games are exact; other stores' copies are matched to Steam (an estimate).
                    how: Some(if game.source == SourceId::Steam {
                        GameMetadataStorageHow::Steam
                    } else {
                        GameMetadataStorageHow::SteamMatch
                    }),
                    steam_app_id: None,
                    epic_checked: None,
                    approximate: None,
                    partial: None,
                    match_key: None,
                    steam_rules: None,
                    checked_at: now(),
                });
            }
            view(game)
        }))
    }

    pub(super) async fn set_custom_media(
        &self,
        game_id: &str,
        kind: CustomMediaKind,
        file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        self.require_game(game_id)?;
        let mut replaced = self
            .state
            .lock()
            .replaced_media
            .remove(game_id)
            .unwrap_or_default();
        self.change_game(game_id, |game| {
            let had_custom = has_custom_media(game, kind);
            let slot = media_slot(game, kind);
            match file_path {
                None => *slot = replaced.remove(&kind).filter(|url| !url.is_empty()),
                Some(path) => {
                    let before = slot.replace(file_url(path));
                    if let Some(before) = before.filter(|url| !had_custom && !url.is_empty()) {
                        replaced.insert(kind, before);
                    }
                }
            }
            let custom = game.user.custom_media.get_or_insert_with(Default::default);
            match file_path {
                None => {
                    custom.shift_remove(&media_kind(kind));
                }
                Some(path) => {
                    custom.insert(media_kind(kind), path.to_string());
                }
            }
        });
        self.state
            .lock()
            .replaced_media
            .insert(game_id.to_string(), replaced);
        self.library_changed(
            LibraryChangedReason::Metadata,
            Some(vec![game_id.to_string()]),
        );
        self.shown(game_id)
    }

    /// The game page asks about a Steam game's Workshop when it is not known: "looked up" once per game, the answer
    /// kept on it.
    pub(super) async fn steam_workshop_check(&self, game_id: &str) -> ApiResult<Option<bool>> {
        let Some(game) = self.game(game_id) else {
            return Ok(None);
        };
        // Asked before: `insert` says so.
        let look_up = steam_workshop_unknown(&game)
            && self.state.lock().workshop_asked.insert(game_id.to_string());
        if !look_up {
            return Ok(game.metadata.steam_tags.and_then(|tags| tags.workshop));
        }
        rt::sleep_ms(800).await;
        let workshop = |metadata: &GameMetadata| {
            let genres = metadata.genres.as_deref().unwrap_or_default();
            !genres.iter().any(|genre| genre == "Card Game")
        };
        // The game as it is now; it may have left the library meanwhile.
        let answer = self
            .change_game(game_id, |game| {
                let answer = workshop(&game.metadata);
                game.metadata
                    .steam_tags
                    .get_or_insert_with(Default::default)
                    .workshop = Some(answer);
                answer
            })
            .unwrap_or_else(|| workshop(&game.metadata));
        log(&format!("steamWorkshopCheck({game_id}) -> {answer}"));
        self.library_changed(
            LibraryChangedReason::Metadata,
            Some(vec![game_id.to_string()]),
        );
        Ok(Some(answer))
    }

    // --- settings --------------------------------------------------------------

    pub(super) async fn get_settings(&self) -> ApiResult<Settings> {
        Ok(self.settings())
    }

    pub(super) async fn update_settings(
        self: &Arc<Self>,
        patch: SettingsPatch,
    ) -> ApiResult<Settings> {
        let next = self.apply_settings(&patch);
        if patch.streaming.is_some() {
            self.parts().streaming.settings_changed(&self.settings());
        }
        if patch.input.is_some() || patch.performance.is_some() {
            self.parts()
                .overlay
                .settings_changed(&self.settings(), Some(&patch));
        }
        let new_credentials = {
            let mut state = self.state.lock();
            let credentials = &state.settings.scrapers.retroachievements;
            let key = format!("{}\n{}", credentials.username, credentials.api_key);
            let new = key != state.retro_key;
            if new {
                state.retro_key = key;
                state.retro_revision += 1;
            }
            new
        };
        if new_credentials {
            let mock = self.clone();
            rt::set_timeout(DIALOG_MS, move || {
                let status = mock.retro_status();
                mock.emitter
                    .emit(PlayOutEvent::RetroachievementsStatus(status));
            });
        }
        Ok(next)
    }

    pub(super) async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        Ok(IgdbLoginStatus {
            rejected: self.state.lock().igdb_rejected,
        })
    }

    pub(super) async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        Ok(self.retro_status())
    }

    pub(super) async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        rt::sleep_ms(DIALOG_MS).await;
        let status = self.retro_status();
        self.emitter
            .emit(PlayOutEvent::RetroachievementsStatus(status.clone()));
        Ok(status)
    }

    pub(super) async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        // The mock has no services to ask: any value containing "bad" or "invalid" is rejected, the rest work.
        rt::sleep_ms(DIALOG_MS).await;
        let credentials = serde_json::to_value(&credentials)?;
        let rejected = credentials.as_object().is_some_and(|values| {
            let mut texts = values.values().filter_map(|value| value.as_str());
            texts.any(looks_rejected)
        });
        if !rejected && service == CredentialService::Igdb {
            self.lift_igdb_rejection();
        }
        Ok(if rejected {
            CredentialCheck {
                status: CredentialCheckStatus::Invalid,
                message: format!("{service}: credentials don't work (mock)"),
            }
        } else {
            CredentialCheck {
                status: CredentialCheckStatus::Valid,
                message: format!("{service}: credentials work (mock)"),
            }
        })
    }

    // --- dialogs ---------------------------------------------------------------

    pub(super) async fn choose_folder(&self, title: Option<&str>) -> ApiResult<Option<String>> {
        // ASCII case folding, as JavaScript's i flag without u.
        static ESDE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)es-?de"));
        rt::sleep_ms(DIALOG_MS).await;
        let title = title.unwrap_or_default();
        let lower = title.to_ascii_lowercase();
        let folder = if ESDE.is_match(title) {
            ESDE_HOME
        } else if lower.contains("core") {
            "C:\\RetroArch-Win64\\cores"
        } else if lower.contains("rom") {
            ROMS_ROOT
        } else {
            "C:\\Games"
        };
        Ok(Some(folder.to_string()))
    }

    pub(super) async fn choose_file(
        &self,
        options: Option<ChooseFileOptions>,
    ) -> ApiResult<Option<String>> {
        // ASCII case folding (JavaScript's i flag without u): the name found is sliced by bytes below.
        static EMULATOR: LazyLock<Regex> =
            LazyLock::new(|| re(r"(?i-u)retroarch|ryujinx|duckstation|snes9x|mgba|flycast|mame"));
        rt::sleep_ms(DIALOG_MS).await;
        let options = options.unwrap_or_default();
        let title = options.title.unwrap_or_default();
        let lower = title.to_ascii_lowercase();
        let extensions: Vec<String> = options
            .filters
            .unwrap_or_default()
            .iter()
            .flat_map(|f| f.extensions.iter().map(|e| e.to_lowercase()))
            .collect();
        let emulator = EMULATOR.find(&title).map(|found| found.as_str());
        if emulator.is_some() || lower.contains("emulator") {
            // Every name the pattern knows is ASCII.
            let name = emulator.map_or_else(
                || "Ryujinx".to_string(),
                |name| format!("{}{}", name[..1].to_uppercase(), &name[1..]),
            );
            return Ok(Some(format!("C:\\Emulators\\{name}\\{name}.exe")));
        }
        let picture = |e: &String| ["png", "jpg", "jpeg", "webp"].contains(&e.as_str());
        let file = if extensions.iter().any(picture) {
            "C:\\Users\\Player\\Pictures\\custom-cover.png"
        } else if extensions.iter().any(|e| e == "exe")
            || lower.contains("exe")
            || lower.contains("game")
        {
            "C:\\Games\\Noita\\noita.exe"
        } else {
            "C:\\Users\\Player\\Downloads\\example.bin"
        };
        Ok(Some(file.to_string()))
    }

    // --- system ----------------------------------------------------------------

    pub(super) async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        Ok(self.system_status())
    }

    pub(super) async fn set_volume(&self, level: f64) -> ApiResult<()> {
        {
            let volume = &mut self.state.lock().system.volume;
            volume.level = js_round(level).clamp(0.0, 100.0);
            if volume.level > 0.0 {
                volume.muted = false;
            }
        }
        self.push_status();
        Ok(())
    }

    pub(super) async fn set_muted(&self, muted: bool) -> ApiResult<()> {
        self.state.lock().system.volume.muted = muted;
        self.push_status();
        Ok(())
    }

    pub(super) async fn set_brightness(&self, percent: f64) -> ApiResult<()> {
        self.state.lock().system.brightness = js_round(percent).clamp(0.0, 100.0);
        self.push_status();
        Ok(())
    }

    pub(super) async fn set_power_mode(&self, mode: PowerMode) -> ApiResult<()> {
        self.state.lock().system.power_mode = mode;
        self.push_status();
        Ok(())
    }

    pub(super) async fn power_action(&self, action: PowerAction) -> ApiResult<()> {
        log(&format!("powerAction({action}) ignored in the mock"));
        Ok(())
    }

    pub(super) async fn open_windows_settings(&self, page: WindowsSettingsPage) -> ApiResult<()> {
        log(&format!(
            "openWindowsSettings({page}) would open ms-settings:{page}"
        ));
        Ok(())
    }

    pub(super) async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        Ok(self.perf_sample())
    }

    // --- app / window ----------------------------------------------------------

    pub(super) async fn get_app_info(&self) -> ApiResult<AppInfo> {
        Ok(AppInfo {
            name: "PlayOut".to_string(),
            version: MOCK_VERSION.to_string(),
            user_data_path: "C:\\Users\\Player\\AppData\\Roaming\\PlayOut".to_string(),
            documents_path: "C:\\Users\\Player\\Documents".to_string(),
            is_packaged: false,
            platform: "win32".to_string(),
        })
    }

    pub(super) async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        Ok(self.state.lock().update_status.clone())
    }

    /// The update status, when it is not in one of `states`: the call has nothing to do.
    fn update_status_unless(&self, states: &[UpdateState]) -> Option<UpdateStatus> {
        let state = self.state.lock();
        let status = &state.update_status;
        (!states.contains(&status.state)).then(|| status.clone())
    }

    pub(super) async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        if let Some(status) = self.update_status_unless(&[UpdateState::Idle, UpdateState::UpToDate])
        {
            return Ok(status);
        }
        self.set_update(UpdateState::Checking, |status| status.version = None);
        rt::sleep_ms(600).await;
        self.set_update(UpdateState::Available, |status| {
            status.version = Some("0.2.0".to_string());
        });
        self.get_update_status().await
    }

    pub(super) async fn download_update(&self) -> ApiResult<UpdateStatus> {
        if let Some(status) = self.update_status_unless(&[UpdateState::Available]) {
            return Ok(status);
        }
        const BYTES_TOTAL: i64 = 122 * 1024 * 1024;
        for percent in (0..100).step_by(5) {
            self.set_update(UpdateState::Downloading, |status| {
                status.percent = Some(percent as f64);
                status.bytes_done = Some(BYTES_TOTAL * percent / 100);
                status.bytes_total = Some(BYTES_TOTAL);
                status.bytes_per_second = Some(6.0 * 1024.0 * 1024.0);
            });
            rt::sleep_ms(200).await;
        }
        self.set_update(UpdateState::Downloaded, |status| {
            status.percent = Some(100.0);
        });
        self.get_update_status().await
    }

    pub(super) async fn install_update(&self) -> ApiResult<UpdateStatus> {
        if let Some(status) = self.update_status_unless(&[UpdateState::Downloaded]) {
            return Ok(status);
        }
        self.set_update(UpdateState::Installing, |_| {});
        rt::sleep_ms(800).await;
        self.set_update(UpdateState::UpToDate, |status| {
            status.version = None;
            status.current_version = "0.2.0".to_string();
        });
        self.get_update_status().await
    }

    pub(super) async fn set_fullscreen(&self, fullscreen: bool) -> ApiResult<()> {
        self.state.lock().fullscreen = fullscreen;
        Ok(())
    }

    pub(super) async fn is_fullscreen(&self) -> ApiResult<bool> {
        Ok(self.state.lock().fullscreen)
    }

    pub(super) async fn open_external(&self, url: &str) -> ApiResult<()> {
        // NOT-PORTED: `window.open(url, '_blank', 'noopener,noreferrer')`: this window is no browser. As the original
        // did without one, the mock says what it would open.
        log(&format!("openExternal({url})"));
        Ok(())
    }

    pub(super) async fn open_path(&self, path: &str) -> ApiResult<()> {
        log(&format!("openPath({path})"));
        Ok(())
    }

    pub(super) async fn show_item_in_folder(&self, path: &str) -> ApiResult<()> {
        log(&format!("showItemInFolder({path})"));
        Ok(())
    }

    pub(super) async fn show_touch_keyboard(&self) -> ApiResult<()> {
        log("showTouchKeyboard()");
        Ok(())
    }

    /// The Library's folder button: every folder counts as there (the mock has no disk).
    pub(super) async fn open_folders(
        &self,
        paths: &[String],
        options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        log(&format!("mock openFolders {paths:?} {options:?}"));
        let recompilations = options.is_some_and(|options| options.recompilations == Some(true));
        let first = recompilations.then(|| "D:\\Emulation\\Recompilations".to_string());
        Ok(OpenFoldersResult {
            opened: first.into_iter().chain(paths.iter().cloned()).collect(),
            missing: Vec::new(),
        })
    }

    /// Settings › Storage: a 1 TB system drive and a 2 TB games drive.
    pub(super) async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        const GB: i64 = 1024 * 1024 * 1024;
        let drive = |root: &str, label: &str, total: i64, free: i64| StorageDrive {
            root: root.to_string(),
            label: Some(label.to_string()),
            total_bytes: total * GB,
            free_bytes: free * GB,
        };
        Ok(vec![
            drive("C:\\", "Windows", 1000, 212),
            drive("D:\\", "Games", 2000, 640),
        ])
    }

    // --- Convert ----------------------------------------------------------------

    pub(super) async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        Ok(self.state.lock().convert_status.clone())
    }

    pub(super) async fn check_convert(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        let direction = convert_pair(&request.platform_id, &request.pair_id).and_then(|pair| {
            if request.reversed {
                pair.backward.as_ref()
            } else {
                Some(&pair.forward)
            }
        });
        let needs = direction
            .and_then(|direction| direction.needs.clone())
            .unwrap_or_default();
        Ok(needs
            .into_iter()
            .map(|need| {
                let keys = need == ConvertNeed::SwitchKeys;
                let file = if keys { "switch\\prod.keys" } else { "ps3\\pkg-key.txt" };
                ConvertMissing {
                    need,
                    message: if keys {
                        "Switch packages that carry a ticket need your prod.keys (packages without one convert without it)."
                    } else {
                        "This conversion needs your own key (mock)."
                    }
                    .to_string(),
                    place: format!(
                        "C:\\Users\\you\\AppData\\Roaming\\playout\\Emulation\\bios\\{file}"
                    ),
                    blocking: !keys,
                }
            })
            .collect())
    }

    pub(super) async fn choose_convert_paths(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        let from = convert_pair(&request.platform_id, &request.pair_id).map(|pair| {
            if request.reversed {
                &pair.right
            } else {
                &pair.left
            }
        });
        let ext = from
            .filter(|from| !from.is_folder())
            .and_then(|from| from.exts.first())
            .map_or("", String::as_str);
        Ok((1..=3)
            .map(|n| format!("D:\\roms\\{}\\Game {n}{ext}", request.platform_id))
            .collect())
    }

    fn emit_convert(&self) {
        let status = self.state.lock().convert_status.clone();
        self.emitter.emit(PlayOutEvent::ConvertProgress(status));
    }

    pub(super) async fn start_convert(
        self: &Arc<Self>,
        request: ConvertRequest,
    ) -> ApiResult<ConvertStatus> {
        let count = request.paths.len();
        let run = {
            let mut state = self.state.lock();
            state.convert_status = ConvertStatus {
                tool: Some(ConvertTool {
                    version: "2.1.0".to_string(),
                }),
                downloading: None,
                running: true,
                items: request
                    .paths
                    .into_iter()
                    .map(|path| ConvertItem {
                        path,
                        state: ConvertItemState::Queued,
                        detail: None,
                        output: None,
                        progress: None,
                    })
                    .collect(),
                error: None,
            };
            state.convert_run += 1;
            state.convert_run
        };
        self.emit_convert();
        let mock = self.clone();
        start(async move {
            // A run started meanwhile has its own items: this one no longer changes them, but still reports.
            let change_item = |index: usize, change: &dyn Fn(&mut ConvertItem)| {
                let mut state = mock.state.lock();
                if state.convert_run == run {
                    if let Some(item) = state.convert_status.items.get_mut(index) {
                        change(item);
                    }
                }
            };
            for index in 0..count {
                change_item(index, &|item| item.state = ConvertItemState::Running);
                mock.emit_convert();
                rt::sleep_ms(700).await;
                change_item(index, &|item| {
                    item.state = ConvertItemState::Done;
                    item.detail = Some("1.2 GB → 640 MB".to_string());
                });
            }
            mock.state.lock().convert_status.running = false;
            mock.emit_convert();
            log("startConvert: done");
        });
        self.get_convert_status().await
    }

    pub(super) async fn stop_convert(&self) -> ApiResult<()> {
        log("stopConvert");
        Ok(())
    }

    pub(super) async fn open_convert_place(&self, need: ConvertNeed) -> ApiResult<()> {
        log(&format!("openConvertPlace: {need}"));
        Ok(())
    }
}

/// The pretend Emulation folder's size, 12.3 GB (whole bytes), and its files.
const MOVE_FILES: i64 = 4821;
fn move_bytes() -> i64 {
    js_round(12.3 * GIB) as i64
}
