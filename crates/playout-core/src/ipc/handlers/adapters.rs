// The calls the handlers make into other modules that are not a plain "same name, same arguments" forward: the
// real services' methods that take an options record or a record of their own module (seams.rs sends those here),
// and the free functions handlers.ts imported from modules of the main process.
//
// Everything the handlers know about those modules' own types is in this one file.

use std::path::Path;

use playout_shared::api::{AddManualGameInput, LaunchGameOptions, RunningGame};
use playout_shared::metadata_edit::MetadataEdit;
use playout_shared::overlay::{PerformanceStatus, PowerChoice};
use playout_shared::overlay_extras::IntelGraphicsStatus;
use playout_shared::peerparty::{OfflineModeStatus, OfflinePlayOutcome, PeerPartyStatus};
use playout_shared::types::{
    CredentialCheck, CredentialService, EmulatorSetupStatus, Game, GameMetadataStatus,
    GameUserPatch, LaunchOption, LaunchResult, MediaKind, Platform, ScanResult, ScannedGame,
    ServiceCredentials, Settings, SourceId,
};
use playout_shared::upgrades::UpgradeStatus;

use crate::emulation::types::EsdeImportUpdate;
use crate::emulator_setup::service::EmulatorSetupService;
use crate::launcher::{Launcher, LauncherService as _};
use crate::overlay::suite::OverlaySuite;
use crate::peerparty::service::{PeerPartyService, RefreshOfflineOptions};
use crate::providers::ProviderRegistry;
use crate::scrapers::types::{EnqueueOptions, MetadataService};
use crate::scrapers::ImageCache;
use crate::services::library_service::{
    ApplyMetadataOptions, LibraryService, MetadataUpdate, UpdateGameOptions,
};
use crate::services::scan_service::ScanService;
use crate::upgrades::service::UpgradesService;

use super::seams::{EnqueueRequest, IntoSeam, MergedLocalMedia, MergedScan};

type R<T> = anyhow::Result<T>;

// --- library ---------------------------------------------------------------------------------------------------------

/// `library.updateGame(id, patch, { byUser })`.
pub(super) fn library_update_game(
    library: &LibraryService,
    id: &str,
    patch: GameUserPatch,
    by_user: bool,
) -> R<Game> {
    IntoSeam::into_seam(library.update_game(
        id,
        patch,
        Some(UpdateGameOptions {
            by_user: Some(by_user),
            ..Default::default()
        }),
    ))
}

/// `library.mergeScan('manual', scanned, { markMissing: false })`.
pub(super) fn library_merge_manual_scan(
    library: &LibraryService,
    scanned: Vec<ScannedGame>,
) -> MergedScan {
    let merge = library.merge_scan(
        SourceId::Manual,
        scanned,
        Some(crate::services::library_service::MergeScanOptions {
            mark_missing: Some(false),
            ..Default::default()
        }),
    );
    MergedScan {
        new_game_ids: merge.new_game_ids,
        local_media: merge
            .local_media
            .into_iter()
            .map(|item| MergedLocalMedia {
                game_id: item.game_id,
                kind: item.kind.into(),
                path: item.path,
            })
            .collect(),
    }
}

/// `library.applyMetadata(u.gameId, { title, metadata, status }, { reason: 'import' })`: the status becomes 'done'
/// when the gamelist entry carried any metadata, and is left alone otherwise.
pub(super) fn library_apply_imported_metadata(
    library: &LibraryService,
    update: &EsdeImportUpdate,
) -> R<()> {
    // `Object.keys(u.metadata).length`: a field the entry did not carry is not a key.
    let carries_metadata = serde_json::to_value(&update.metadata)
        .ok()
        .and_then(|value| value.as_object().map(|fields| !fields.is_empty()))
        .unwrap_or(false);
    library.apply_metadata(
        &update.game_id,
        MetadataUpdate {
            title: update.title.clone(),
            metadata: Some(update.metadata.clone()),
            status: carries_metadata.then_some(GameMetadataStatus::Done),
            ..Default::default()
        },
        Some(ApplyMetadataOptions {
            reason: Some(crate::services::library_service::ApplyMetadataReason::Import),
            ..Default::default()
        }),
    )?;
    Ok(())
}

/// `library.applyImportedState(u.gameId, { favorite, hidden, playCount, playtimeMinutes, lastPlayed, emulatorId })`.
pub(super) fn library_apply_imported_state(library: &LibraryService, update: &EsdeImportUpdate) {
    let _ = library.apply_imported_state(
        &update.game_id,
        crate::services::library_service::ImportedState {
            favorite: update.favorite,
            hidden: update.hidden,
            play_count: update.play_count,
            playtime_minutes: update.playtime_minutes,
            last_played: update.last_played.clone(),
            emulator_id: update.emulator_id.clone(),
        },
    );
}

// --- the manual provider -----------------------------------------------------------------------------------------------

/// `providers.manual.addGame(input)`.
pub(super) async fn manual_add_game(
    providers: &ProviderRegistry,
    input: AddManualGameInput,
) -> R<ScannedGame> {
    IntoSeam::into_seam(
        providers
            .manual
            .add_game(crate::providers::types::ManualGameInput {
                exe_path: input.exe_path,
                title: input.title,
                args: input.args,
                cwd: input.cwd,
            })
            .await,
    )
}

/// `providers.manual.platforms()`.
pub(super) fn manual_platforms(providers: &ProviderRegistry) -> Vec<Platform> {
    providers.manual.platforms()
}

/// `providers.manual.scanFolder(folder)`.
pub(super) async fn manual_scan_folder(
    providers: &ProviderRegistry,
    folder: &str,
) -> R<Vec<ScannedGame>> {
    IntoSeam::into_seam(providers.manual.scan_folder(folder).await)
}

/// `providers.manual.findPrograms(game)`.
pub(super) async fn manual_find_programs(
    providers: &ProviderRegistry,
    game: &Game,
) -> R<Vec<LaunchOption>> {
    IntoSeam::into_seam(providers.manual.find_programs(game).await)
}

// --- scanning, emulator setup ----------------------------------------------------------------------------------------

/// `scan.run(ids)`: a full scan ('user', the default reason).
pub(super) async fn scan_run(scan: &ScanService, ids: Option<&[SourceId]>) -> R<ScanResult> {
    IntoSeam::into_seam(scan.run(ids, None).await)
}

/// `emulatorSetup.setup(ids)`.
pub(super) async fn emulator_setup_setup(
    setup: &EmulatorSetupService,
    ids: Option<Vec<String>>,
) -> R<EmulatorSetupStatus> {
    IntoSeam::into_seam(setup.setup(ids.as_deref()).await)
}

// --- launching ---------------------------------------------------------------------------------------------------------

/// `launcher.launch(game, opts)`: the options the renderer may set (never `streamed`).
pub(super) async fn launcher_launch(
    launcher: &Launcher,
    game: &Game,
    options: Option<LaunchGameOptions>,
) -> R<LaunchResult> {
    IntoSeam::into_seam(
        launcher
            .launch(
                game,
                options.map(|o| crate::launcher::types::LaunchOptions {
                    emulator_id: o.emulator_id,
                    launch_option_id: o.launch_option_id,
                    ..Default::default()
                }),
            )
            .await,
    )
}

/// `launcher.running()`, as the API answers it (the game and when it started).
pub(super) fn launcher_running(launcher: &Launcher) -> Option<RunningGame> {
    launcher.running().map(|running| RunningGame {
        game_id: running.game_id,
        started_at: running.started_at,
    })
}

/// `peerParty.status(gameId)` (its scan of the game's folder started, the default).
pub(super) async fn peer_party_status(
    peer_party: &PeerPartyService,
    game_id: &str,
) -> R<PeerPartyStatus> {
    IntoSeam::into_seam(peer_party.status(game_id, None).await)
}

/// `peerParty.playOffline(gameId, launchOptionId ? { launchOptionId } : {})`.
pub(super) async fn peer_party_play_offline(
    peer_party: &PeerPartyService,
    game_id: &str,
    launch_option_id: Option<&str>,
) -> R<OfflinePlayOutcome> {
    IntoSeam::into_seam(
        peer_party
            .play_offline(
                game_id,
                Some(crate::peerparty::service::PlayOfflineOptions {
                    launch_option_id: launch_option_id.map(str::to_string),
                }),
            )
            .await,
    )
}

/// `peerParty.refreshOffline({ force: true })`.
pub(super) async fn peer_party_refresh_offline_forced(
    peer_party: &PeerPartyService,
) -> R<OfflineModeStatus> {
    IntoSeam::into_seam(
        peer_party
            .refresh_offline(Some(RefreshOfflineOptions { force: Some(true) }))
            .await,
    )
}

// --- metadata ----------------------------------------------------------------------------------------------------------

/// `metadata.enqueue(gameIds, options)`; no options at all when the handler gave none.
pub(super) fn metadata_enqueue(
    metadata: &MetadataService,
    game_ids: &[String],
    options: EnqueueRequest,
) -> u32 {
    let options = (options != EnqueueRequest::default()).then(|| EnqueueOptions {
        force: options.force,
        retry_failed: options.retry_failed,
        missing_art: options.missing_art,
        ..Default::default()
    });
    metadata.enqueue(game_ids, options) as u32
}

/// `imageCache.importLocal(gameId, kind, path)`.
pub(super) async fn image_cache_import_local(
    cache: &ImageCache,
    game_id: &str,
    kind: MediaKind,
    file_path: &str,
) -> Option<String> {
    cache.import_local(game_id, kind, file_path, None).await
}

/// `imageCache.importCustom(gameId, kind, file)`.
pub(super) async fn image_cache_import_custom(
    cache: &ImageCache,
    game_id: &str,
    kind: MediaKind,
    file_path: &str,
) -> Option<String> {
    cache.import_custom(game_id, kind, file_path).await
}

/// `imageCache.remove(gameId, kind?, { custom })`.
pub(super) async fn image_cache_remove(
    cache: &ImageCache,
    game_id: &str,
    kind: Option<MediaKind>,
    custom: bool,
) -> R<()> {
    let options =
        custom.then(|| crate::scrapers::types::ImageCacheRemoveOptions { custom: Some(true) });
    IntoSeam::into_seam(cache.remove(game_id, kind, options).await)
}

/// The ids "Refresh missing" names (scrapers/missing-art.ts `missingTargets`).
pub(super) fn missing_targets(games: &[Game]) -> Vec<String> {
    crate::scrapers::missing_art::missing_targets(games, None)
}

/// `parseMetadataEdit(edit)` (metadata-edits/schema.ts): the edit checked and tidied, or why it is refused.
pub(super) fn parse_metadata_edit(edit: &MetadataEdit) -> R<MetadataEdit> {
    let raw = serde_json::to_value(edit)?;
    Ok(crate::metadata_edits::schema::parse_metadata_edit(&raw)?)
}

/// `testCredentials(service, credentials)` (scrapers/credential-check.ts). Never fails for a network or service
/// problem: those come back as `unchecked`.
pub(super) async fn test_credentials(
    service: CredentialService,
    credentials: ServiceCredentials,
) -> R<CredentialCheck> {
    IntoSeam::into_seam(
        crate::scrapers::credential_check::test_credentials(service, credentials).await,
    )
}

/// `igdbScraper.loginRejected(settings)`.
pub(super) fn igdb_login_rejected(settings: &Settings) -> bool {
    crate::scrapers::igdb::IGDB_SCRAPER.login_rejected(settings)
}

// --- upgrades, overlay ---------------------------------------------------------------------------------------------------

/// `upgrades.upgradeStatus(gameId)`.
pub(super) async fn upgrades_status(upgrades: &UpgradesService, game_id: &str) -> R<UpgradeStatus> {
    IntoSeam::into_seam(upgrades.upgrade_status(game_id, None).await)
}

/// `overlay.applyPowerProfile(profile, forGame, options)`.
pub(super) async fn overlay_apply_power_profile(
    overlay: &OverlaySuite,
    profile: Option<PowerChoice>,
    for_game: Option<Option<&str>>,
    target_fps: Option<u32>,
) -> R<PerformanceStatus> {
    let profile = match profile {
        Some(profile) => playout_shared::api::ApplyPowerProfileChoice::Profile(profile),
        None => playout_shared::api::ApplyPowerProfileChoice::None,
    };
    // `opts` is undefined when the renderer sent no options; an options object without a frame rate is `{}`.
    let options = target_fps.map(|fps| playout_shared::api::ApplyPowerProfileOptions {
        target_fps: Some(fps),
    });
    IntoSeam::into_seam(
        overlay
            .apply_power_profile(profile, for_game, options)
            .await,
    )
}

/// `overlay.intel.set('enduranceGaming', value)`.
pub(super) async fn intel_set_endurance_gaming(
    overlay: &OverlaySuite,
    value: &str,
) -> R<IntelGraphicsStatus> {
    IntoSeam::into_seam(
        overlay
            .intel
            .set(
                crate::intel::intel_graphics::IntelFeature::EnduranceGaming,
                value,
            )
            .await,
    )
}

// --- streaming ---------------------------------------------------------------------------------------------------------

/// Whether `id` is a paired host's game (`parseRemoteGameId(id)` is not null).
pub(super) fn is_remote_game_id(id: &str) -> bool {
    crate::streaming::remote_library::parse_remote_game_id(id).is_some()
}

// --- start at login ------------------------------------------------------------------------------------------------------

/// Linux: whether the XDG autostart entry is there (system/linux-autostart.ts `isAutostartEnabled()`).
pub(super) async fn is_autostart_enabled() -> bool {
    crate::system::linux_autostart::is_autostart_enabled(None).await
}

/// Linux: write or remove the XDG autostart entry (`setAutostart(enabled)`).
pub(super) async fn set_autostart(enabled: bool) -> R<()> {
    IntoSeam::into_seam(crate::system::linux_autostart::set_autostart(enabled, None, None).await)
}

/// The folder `path` names, when it is one (`fs.stat(path).isDirectory()`, false when it cannot be read).
pub(super) async fn is_directory(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|stat| stat.is_dir())
        .unwrap_or(false)
}
