//! Part of the port of index.ts (see mod.rs): the library helpers and the mock's background work (emulator setup and
//! updates, metadata scrapes, scans, play sessions, the system status, store accounts and their imports).

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::f64::consts::PI;
use std::sync::Arc;

use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, CustomMediaKind};
use playout_shared::hltb_time::hltb_times_due;
use playout_shared::platforms::{PC_PLATFORM, STORE_PLATFORMS};
use playout_shared::types::{
    AccountStatus, ArtProgressStage, EmulatorSetupItem, EmulatorSetupItemState,
    EmulatorSetupProgress, EmulatorSetupProgressStage, EmulatorSetupStatus, EmulatorStatus,
    EmulatorUpdateItem, EmulatorUpdateItemResult, EmulatorUpdateReport, Game, GameMetadata,
    GameMetadataHltb, GameMetadataStatus, HltbProgress, HltbProgressSource, IgdbLoginStatus,
    ImportOwnedResultSource, LaunchError, LaunchErrorPayload, LaunchResult, LibraryChangedReason,
    MetadataLane, MetadataProgress, MetadataProgressStatus, PerfSample, Platform, PlayOutEvent,
    PlayOutEventName, PlaySession, RetroAchievementsStatus, RetroAchievementsStatusState,
    ScanProgress, ScanProgressPhase, ScanResult, SessionEndedPayload, SessionStartedPayload,
    SourceId, SourceStatus, StoreSourceId, SystemStatus, SystemStatusBattery, UpdateState,
    UpdateStatus, STORE_SOURCES,
};

use super::accounts::owned_games;
use super::data::SOURCE_NAMES;
use super::fixtures::{short_id, Discoverable, DiscoverableScrape};
use super::systems::{
    emulator_statuses, setup_exe_of, system_platforms, MOCK_SETUP_ROOT, SETUP_EMULATORS,
};
use super::{
    emulation_dir_of, has_custom_media, id_seed, js_round, locale_compare, log, looks_rejected,
    media_slot, now, parse_ms, report_error, start, HltbRun, Mock, RunningSession, SetupVersion,
    SourceState, ALL_SOURCES, BATTERY_AT_START, HLTB_MOCK_MISS_RETRY_MS, HLTB_MOCK_STEP_MS,
    IMPORT_MS, SCAN_MS, SCRAPE_STEP_MS, SESSION_MS, STATUS_INTERVAL_MS,
};
use crate::rt;

/// An emulator a setup or update run works on.
#[derive(Debug, Clone)]
pub(super) struct SetupTarget {
    pub(super) id: String,
    pub(super) name: String,
}

/// Every emulator PlayOut sets up, in the catalog's order.
pub(super) fn setup_targets() -> Vec<SetupTarget> {
    SETUP_EMULATORS
        .iter()
        .map(|e| SetupTarget {
            id: e.id.to_string(),
            name: e.name.to_string(),
        })
        .collect()
}

/// The release channel an emulator's newer builds come from; `None`: it publishes none.
fn mock_channel(id: &str) -> Option<&'static str> {
    Some(match id {
        "DUCKSTATION" => "preview",
        "PCSX2" => "nightly",
        "RPCS3" => "nightly",
        "DOLPHIN" => "dev",
        "PPSSPP" => "dev",
        "FLYCAST" => "dev",
        "AZAHAR" => "pre-release",
        "MELONDS" => "nightly",
        "MGBA" => "nightly",
        "RYUJINX" => "canary",
        "SCUMMVM" => "daily",
        "MAME" => "stable",
        "RETROARCH" => "nightly",
        _ => return None,
    })
}

/// What a scan adds up over its sources.
#[derive(Debug, Default)]
pub(super) struct ScanTotals {
    pub(super) result: ScanResult,
    pub(super) new_ids: Vec<String>,
}

/// The counts [`Mock::merge_owned`] reports.
struct MergeCounts {
    imported: i64,
    added: i64,
    removed: i64,
}

/// `{ ...base, ...over }`: the fields `over` has win.
fn merge_metadata(base: GameMetadata, over: GameMetadata) -> GameMetadata {
    let mut unknown = base.unknown;
    unknown.extend(over.unknown);
    macro_rules! merged {
        ($($field:ident),+ $(,)?) => {
            GameMetadata { $($field: over.$field.or(base.$field)),+, unknown }
        };
    }
    merged!(
        description,
        short_description,
        release_date,
        developers,
        publishers,
        genres,
        tags,
        rating,
        players,
        name_match_rules,
        name_match_checked,
        rematch,
        rematch_tried,
        scrape_missed,
        cover_missing,
        hltb,
        local_players,
        launchbox_genres,
        recomp,
        review_score,
        steam_tags,
        difficulty,
        achievements,
        current_players,
        peak_players,
        steam_screenshots,
        storage,
        links,
        sources,
        updated_at,
    )
}

/// Put a found scrape on the game: with `force` over what it has, else only where it has nothing. The user's own art
/// stays.
fn apply_scrape(game: &mut Game, found: DiscoverableScrape, force: bool) {
    let before = std::mem::take(&mut game.metadata);
    let mut sources = before.sources.clone().unwrap_or_default();
    sources.extend(found.metadata.sources.clone().unwrap_or_default());
    let mut metadata = if force {
        found.metadata
    } else {
        merge_metadata(found.metadata, before)
    };
    metadata.sources = Some(sources);
    metadata.updated_at = Some(now());
    game.metadata = metadata;

    let media = found.media;
    for (kind, url) in [
        (CustomMediaKind::Cover, media.cover),
        (CustomMediaKind::Hero, media.hero),
        (CustomMediaKind::Logo, media.logo),
        (CustomMediaKind::Icon, media.icon),
    ] {
        let Some(url) = url else { continue };
        if has_custom_media(game, kind) {
            continue;
        }
        let slot = media_slot(game, kind);
        if force || slot.as_deref().unwrap_or_default().is_empty() {
            *slot = Some(url);
        }
    }
    if media.screenshots.is_some() && (force || game.media.screenshots.is_none()) {
        game.media.screenshots = media.screenshots;
    }
    if media.video.is_some()
        && (force || game.media.video.as_deref().unwrap_or_default().is_empty())
    {
        game.media.video = media.video;
    }
}

impl Mock {
    /// The TS `setUpdate`: the new state with what every state keeps (versions, manual, the release page), `patch`
    /// over it.
    pub(super) fn set_update(&self, state: UpdateState, patch: impl FnOnce(&mut UpdateStatus)) {
        let status = {
            let mut s = self.state.lock();
            let before = &s.update_status;
            let mut next = UpdateStatus {
                state,
                current_version: before.current_version.clone(),
                version: before.version.clone(),
                manual: before.manual,
                release_url: before.release_url.clone(),
                percent: None,
                bytes_done: None,
                bytes_total: None,
                bytes_per_second: None,
                message: None,
            };
            patch(&mut next);
            s.update_status = next.clone();
            next
        };
        self.emitter.emit(PlayOutEvent::UpdateStatus(status));
    }

    pub(super) fn retro_status(&self) -> RetroAchievementsStatus {
        let (credentials, revision) = {
            let state = self.state.lock();
            (
                state.settings.scrapers.retroachievements.clone(),
                state.retro_revision,
            )
        };
        let (username, api_key) = (credentials.username, credentials.api_key);
        let status = |state| RetroAchievementsStatus {
            state,
            user: None,
            avatar: None,
            points: None,
            softcore_points: None,
            matched: None,
            roms: None,
            synced_at: None,
            message: None,
            revision,
        };
        if username.trim().is_empty() || api_key.trim().is_empty() {
            return status(RetroAchievementsStatusState::SignedOut);
        }
        if looks_rejected(&format!("{username}{api_key}")) {
            return RetroAchievementsStatus {
                message: Some("RetroAchievements rejected the Web API key. (mock)".to_string()),
                ..status(RetroAchievementsStatusState::Invalid)
            };
        }
        let roms = self
            .games
            .lock()
            .values()
            .filter(|g| g.source == SourceId::Rom)
            .count() as i64;
        RetroAchievementsStatus {
            user: Some(username.trim().to_string()),
            points: Some(1234),
            softcore_points: Some(56),
            roms: Some(roms),
            matched: Some((roms + 1) / 2),
            synced_at: Some(now()),
            ..status(RetroAchievementsStatusState::SignedIn)
        }
    }

    // --- library helpers --------------------------------------------------------

    fn installed_count(&self, source: SourceId) -> i64 {
        self.games
            .lock()
            .values()
            .filter(|g| g.source == source && g.installed)
            .count() as i64
    }

    pub(super) fn sorted_platforms(&self) -> Vec<Platform> {
        let mut list: Vec<Platform> = self.state.lock().platforms.values().cloned().collect();
        list.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| locale_compare(&a.name, &b.name))
        });
        list
    }

    pub(super) fn game_counts_by_platform(&self) -> IndexMap<String, i64> {
        let mut counts = IndexMap::new();
        for g in self.games.lock().values().filter(|g| g.installed) {
            *counts.entry(g.platform_id.clone()).or_insert(0) += 1;
        }
        counts
    }

    pub(super) fn register_platform_for(&self, game: &Game) {
        let mut state = self.state.lock();
        if state.platforms.contains_key(&game.platform_id) {
            return;
        }
        let new: Vec<Platform> = match game.source.as_store() {
            Some(store) => {
                // Under the store's id, as the original's `platforms.set(game.source, ..)`.
                let platform = STORE_PLATFORMS[&store].clone();
                state.platforms.insert(store.as_str().to_string(), platform);
                return;
            }
            None if game.source == SourceId::Manual => vec![PC_PLATFORM.clone()],
            None => system_platforms(std::slice::from_ref(&game.platform_id)),
        };
        for platform in new {
            state.platforms.insert(platform.id.clone(), platform);
        }
    }

    pub(super) fn add_game(&self, mut game: Game, scrape: Option<DiscoverableScrape>) -> Game {
        game.added_at = now();
        self.games.lock().insert(game.id.clone(), game.clone());
        self.register_platform_for(&game);
        self.state
            .lock()
            .pending_scrape
            .insert(game.id.clone(), scrape);
        game
    }

    pub(super) fn emulators(&self) -> Vec<EmulatorStatus> {
        let state = self.state.lock();
        let emulators = &state.settings.emulators;
        emulator_statuses(
            &emulators.overrides,
            emulators.cores_dir.as_deref(),
            Some(&state.setup_installed),
        )
    }

    pub(super) fn source_statuses(&self) -> Vec<SourceStatus> {
        ALL_SOURCES
            .iter()
            .map(|id| {
                let game_count = self.installed_count(*id);
                let state = self.state.lock();
                let scanned = state.source_state.get(id);
                SourceStatus {
                    id: *id,
                    name: SOURCE_NAMES[id].to_string(),
                    enabled: state
                        .settings
                        .library
                        .sources
                        .get(id)
                        .is_none_or(|source| source.enabled),
                    client: self.clients[id].clone(),
                    last_scan_at: scanned.and_then(|s| s.last_scan_at.clone()),
                    game_count,
                    error: scanned.and_then(|s| s.error.clone()),
                }
            })
            .collect()
    }

    // --- emulator setup (Settings > Emulators > PlayOut emulators) --------------------
    // Nothing is set up at first; a run takes a few seconds per emulator, three at a time, like the real service.

    pub(super) fn setup_status(&self) -> EmulatorSetupStatus {
        let state = self.state.lock();
        let emulation_dir = emulation_dir_of(&state.settings);
        EmulatorSetupStatus {
            root: MOCK_SETUP_ROOT.to_string(),
            bios_dir: format!("{emulation_dir}\\bios"),
            emulation_dir,
            items: setup_targets()
                .into_iter()
                .map(|e| {
                    let installed = state.setup_installed.contains(&e.id);
                    let version = state.setup_versions.get(&e.id).filter(|_| installed);
                    EmulatorSetupItem {
                        state: if state.setup_running.contains(&e.id) {
                            EmulatorSetupItemState::Installing
                        } else if installed {
                            EmulatorSetupItemState::Installed
                        } else {
                            EmulatorSetupItemState::Missing
                        },
                        exe: installed.then(|| setup_exe_of(&e.id)).flatten(),
                        version: version.map(|v| v.version.clone()),
                        channel: version.and_then(|v| v.channel.clone()),
                        error: None,
                        id: e.id,
                        name: e.name,
                    }
                })
                .collect(),
            progress: state.setup_progress.clone(),
            notices: state.setup_notices.clone(),
            last_update: state.last_update.clone(),
        }
    }

    fn emit_setup(&self, progress: EmulatorSetupProgress) {
        self.state.lock().setup_progress = progress.clone();
        self.emitter
            .emit(PlayOutEvent::EmulatorSetupProgress(progress));
    }

    /// Runs one mock setup: runtimes, then three workers over the emulators, then BIOS. Like the real service, every
    /// target stays `installing` until its worker finishes it; `current` lists only the emulators a worker is on right
    /// now.
    pub(super) async fn run_setup(self: Arc<Self>, targets: Vec<SetupTarget>) {
        let total = targets.len() as i64;
        let sizes: Vec<f64> = (0..targets.len())
            .map(|i| (30_000_000 + ((i * 37) % 9) * 20_000_000) as f64)
            .collect();
        let bytes_total = sizes.iter().sum::<f64>() as i64;
        let active: RefCell<HashSet<String>> = RefCell::default();
        let bytes_done = Cell::new(0.0_f64);
        let done = Cell::new(0_i64);
        let report = || {
            let current = targets
                .iter()
                .filter(|e| active.borrow().contains(&e.id))
                .map(|e| e.name.clone())
                .collect();
            self.emit_setup(EmulatorSetupProgress {
                done: done.get(),
                total,
                stage: Some(EmulatorSetupProgressStage::Emulators),
                current: Some(current),
                // Whole bytes (the original's sixths of a size were fractions).
                bytes_done: Some(js_round(bytes_done.get()) as i64),
                bytes_total: Some(bytes_total),
                ..Default::default()
            });
        };
        let stage = |stage| EmulatorSetupProgress {
            done: done.get(),
            total,
            stage: Some(stage),
            ..Default::default()
        };
        self.state
            .lock()
            .setup_running
            .extend(targets.iter().map(|e| e.id.clone()));
        self.emit_setup(stage(EmulatorSetupProgressStage::Runtimes));
        rt::sleep_ms(1200).await;
        let queue: RefCell<VecDeque<(&SetupTarget, f64)>> =
            RefCell::new(targets.iter().zip(sizes).collect());
        let worker = || async {
            loop {
                let next = queue.borrow_mut().pop_front();
                let Some((e, size)) = next else { break };
                active.borrow_mut().insert(e.id.clone());
                report();
                for _ in 0..6 {
                    rt::sleep_ms(300).await;
                    bytes_done.set(bytes_done.get() + size / 6.0);
                    report();
                }
                active.borrow_mut().remove(&e.id);
                {
                    let mut state = self.state.lock();
                    state.setup_running.remove(&e.id);
                    state.setup_installed.insert(e.id.clone());
                }
                done.set(done.get() + 1);
                report();
            }
        };
        futures::join!(worker(), worker(), worker());
        self.emit_setup(stage(EmulatorSetupProgressStage::Bios));
        rt::sleep_ms(800).await;
        self.state.lock().setup_notices =
            vec!["RPCS3 has no PS3 firmware yet: put PS3UPDAT.PUP in the BIOS folder.".to_string()];
        self.emit_setup(EmulatorSetupProgress::default());
        let ids: Vec<&str> = targets.iter().map(|e| e.id.as_str()).collect();
        log(&format!("set up {}", ids.join(", ")));
    }

    // --- Update all emulators (mock) ---------------------------------------------------------------------------
    // Model 2 publishes no newer builds; PCSX2 is "open" the first time (left alone); DuckStation is already current
    // after its first update; the others get a new nightly each time.

    pub(super) async fn run_update(&self) {
        let (update_runs, targets) = {
            let mut state = self.state.lock();
            state.update_runs += 1;
            let mut targets = setup_targets();
            targets.retain(|e| state.setup_installed.contains(&e.id));
            (state.update_runs, targets)
        };
        let version_of = |id: &str| {
            self.state
                .lock()
                .setup_versions
                .get(id)
                .map(|v| v.version.clone())
        };
        // In the catalog's order: each target's result lands at its place.
        let mut items: Vec<Option<EmulatorUpdateItem>> = vec![None; targets.len()];
        let mut candidates = Vec::new();
        for (place, e) in targets.iter().enumerate() {
            match mock_channel(&e.id) {
                Some(channel) => candidates.push((place, e, channel)),
                None => {
                    items[place] = Some(EmulatorUpdateItem {
                        id: e.id.clone(),
                        name: e.name.clone(),
                        result: EmulatorUpdateItemResult::Unavailable,
                        from: Some(version_of(&e.id).unwrap_or_else(|| "1.1a".to_string())),
                        to: None,
                        channel: None,
                        error: None,
                    });
                }
            }
        }
        let total = candidates.len() as i64;
        for (done, (place, e, channel)) in candidates.into_iter().enumerate() {
            let done = done as i64;
            self.emit_setup(EmulatorSetupProgress {
                done,
                total,
                stage: Some(EmulatorSetupProgressStage::Updates),
                current: Some(vec![e.name.clone()]),
                bytes_done: Some(done * 40_000_000),
                bytes_total: Some(total * 40_000_000),
                ..Default::default()
            });
            rt::sleep_ms(350).await;
            let from = version_of(&e.id).unwrap_or_else(|| "v1.0".to_string());
            let item = |result| EmulatorUpdateItem {
                id: e.id.clone(),
                name: e.name.clone(),
                result,
                from: Some(from.clone()),
                to: None,
                channel: Some(channel.to_string()),
                error: None,
            };
            items[place] = Some(match e.id.as_str() {
                "PCSX2" if update_runs == 1 => item(EmulatorUpdateItemResult::Running),
                "DUCKSTATION" if update_runs > 1 => EmulatorUpdateItem {
                    to: Some(from.clone()),
                    ..item(EmulatorUpdateItemResult::Current)
                },
                "MELONDS" if update_runs == 1 => EmulatorUpdateItem {
                    error: Some("melonds.kuribo64.net answered 503".to_string()),
                    ..item(EmulatorUpdateItemResult::Failed)
                },
                _ => {
                    let to = format!("{channel}-{}.{update_runs}", &now()[..10]);
                    self.state.lock().setup_versions.insert(
                        e.id.clone(),
                        SetupVersion {
                            version: to.clone(),
                            channel: Some(channel.to_string()),
                        },
                    );
                    EmulatorUpdateItem {
                        to: Some(to),
                        ..item(EmulatorUpdateItemResult::Updated)
                    }
                }
            });
        }
        let items: Vec<EmulatorUpdateItem> = items.into_iter().flatten().collect();
        let line: Vec<String> = items
            .iter()
            .map(|i| format!("{}={}", i.id, i.result))
            .collect();
        self.state.lock().last_update = Some(EmulatorUpdateReport { at: now(), items });
        self.emit_setup(EmulatorSetupProgress::default());
        log(&format!("updated emulators: {}", line.join(", ")));
    }

    pub(super) fn lift_igdb_rejection(&self) {
        if !std::mem::replace(&mut self.state.lock().igdb_rejected, false) {
            return;
        }
        self.emitter
            .emit(PlayOutEvent::IgdbLogin(IgdbLoginStatus { rejected: false }));
    }

    // --- metadata jobs ------------------------------------------------------------

    async fn scrape(self: Arc<Self>, ids: Vec<String>, force: bool) {
        self.state.lock().scrape_runs += 1;
        self.scrape_queue(ids, force).await;
        let last = {
            let mut state = self.state.lock();
            state.scrape_runs -= 1;
            state.scrape_runs == 0
        };
        if last {
            self.art_progress(ArtProgressStage::Cover, 0, 0);
        }
    }

    async fn scrape_queue(&self, ids: Vec<String>, force: bool) {
        let queue: Vec<String> = {
            let games = self.games.lock();
            ids.into_iter()
                .filter(|id| games.contains_key(id))
                .collect()
        };
        for (i, id) in queue.iter().enumerate() {
            let remaining = (queue.len() - i - 1) as i64;
            let pending = self.change_game(id, |game| {
                game.metadata_status = GameMetadataStatus::Pending;
            });
            if pending.is_none() {
                continue;
            }
            // One queue here, so a game's cover and the rest of its art land together: the bar shows the cover stage.
            self.art_progress(ArtProgressStage::Cover, i, queue.len());
            // The real service reports both lanes (ARCHITECTURE.md §4.6); the mock has one queue, so every game is
            // "in the full lane" and the cover lane is always empty.
            let progress = |status, remaining: i64, message, done: usize| {
                self.emitter
                    .emit(PlayOutEvent::MetadataProgress(MetadataProgress {
                        game_id: id.clone(),
                        status,
                        remaining,
                        message,
                        lane: Some(MetadataLane::Full),
                        queued: Some(remaining),
                        cover_lane: Some(0),
                        full_lane: Some(remaining),
                        done: Some(done as i64),
                    }));
            };
            progress(MetadataProgressStatus::Pending, remaining + 1, None, i);
            rt::sleep_ms(SCRAPE_STEP_MS).await;
            if !self.games.lock().contains_key(id) {
                continue;
            }
            let queued = self.state.lock().pending_scrape.remove(id);
            let outcome = self.change_game(id, |game| {
                let found = match queued {
                    Some(Some(scrape)) => {
                        apply_scrape(game, scrape, force);
                        true
                    }
                    Some(None) => false,
                    None => {
                        // An existing library game: the scrape "succeeds" unless nothing is known about it at all.
                        let known = |text: &Option<String>| {
                            text.as_deref().is_some_and(|text| !text.is_empty())
                        };
                        let found = known(&game.media.cover) || known(&game.metadata.description);
                        if found {
                            game.metadata.updated_at = Some(now());
                        }
                        found
                    }
                };
                game.metadata_status = if found {
                    GameMetadataStatus::Done
                } else {
                    GameMetadataStatus::Failed
                };
                (found, game.title.clone())
            });
            let Some((found, title)) = outcome else {
                continue;
            };
            let (status, message) = if found {
                (MetadataProgressStatus::Done, None)
            } else {
                (
                    MetadataProgressStatus::Failed,
                    Some(format!("No match found for \"{title}\"")),
                )
            };
            progress(status, remaining, message, i + 1);
            self.library_changed(LibraryChangedReason::Metadata, Some(vec![id.clone()]));
        }
    }

    pub(super) fn scrape_in_background(self: &Arc<Self>, ids: Vec<String>, force: bool) {
        if !ids.is_empty() {
            start(self.clone().scrape(ids, force));
        }
    }

    // --- scanning ------------------------------------------------------------------

    pub(super) async fn scan_one(
        &self,
        id: SourceId,
        index: usize,
        first: bool,
        totals: &Mutex<ScanTotals>,
    ) {
        let emit = |phase, found: i64, message: Option<String>| {
            self.emitter.emit(PlayOutEvent::ScanProgress(ScanProgress {
                source_id: id,
                phase,
                found,
                message,
            }));
        };
        let scanned = || {
            self.state.lock().source_state.insert(
                id,
                SourceState {
                    last_scan_at: Some(now()),
                    error: None,
                },
            );
        };
        rt::sleep_ms(index as u64 * 120).await;
        emit(ScanProgressPhase::Detecting, 0, None);
        rt::sleep_ms((SCAN_MS * 0.25) as u64).await;
        if !self.clients[&id].installed {
            let message = format!("{} is not installed", SOURCE_NAMES[&id]);
            emit(ScanProgressPhase::Done, 0, Some(message));
            scanned();
            return;
        }
        let no_roms_root = || {
            let state = self.state.lock();
            let root = state.settings.library.roms_root.as_deref();
            root.unwrap_or_default().is_empty()
        };
        if id == SourceId::Rom && no_roms_root() {
            let message = "No ROM folder selected".to_string();
            emit(ScanProgressPhase::Done, 0, Some(message));
            scanned();
            return;
        }
        emit(ScanProgressPhase::Scanning, 0, None);
        let existing: Vec<String> = self
            .games
            .lock()
            .values()
            .filter(|g| g.source == id && g.installed)
            .map(|g| g.title.clone())
            .collect();
        let candidate: Option<Discoverable> = if first {
            self.state.lock().discoverable.get(&id).cloned()
        } else {
            None
        };
        let steps = existing.len() + usize::from(candidate.is_some());
        // setTimeout drops the fraction of a millisecond.
        let step_ms = ((SCAN_MS * 0.6) / steps.max(1) as f64) as u64;
        let updated = existing.len() as i64;
        let mut found = 0;
        for title in existing {
            rt::sleep_ms(step_ms).await;
            found += 1;
            emit(ScanProgressPhase::Scanning, found, Some(title));
        }
        if let Some(candidate) = candidate {
            rt::sleep_ms(step_ms).await;
            let game = self.add_game(candidate.game, candidate.scrape);
            self.state.lock().discoverable.shift_remove(&id);
            found += 1;
            {
                let mut totals = totals.lock();
                totals.result.added += 1;
                totals.new_ids.push(game.id);
            }
            emit(ScanProgressPhase::Scanning, found, Some(game.title));
        }
        {
            let mut totals = totals.lock();
            totals.result.updated += updated;
            if id == SourceId::Rom {
                totals.result.unknown_folders = Some(vec!["bios".to_string(), "tools".to_string()]);
            }
        }
        scanned();
        rt::sleep_ms((SCAN_MS * 0.15) as u64).await;
        emit(ScanProgressPhase::Done, found, None);
    }

    // --- sessions -------------------------------------------------------------------

    pub(super) fn launch_failed(
        &self,
        game_id: &str,
        error: LaunchError,
        launch_option_id: Option<String>,
    ) -> LaunchResult {
        log(&format!("launch of {game_id} failed: {}", error.message));
        self.emitter
            .emit(PlayOutEvent::LaunchError(LaunchErrorPayload {
                game_id: game_id.to_string(),
                error: error.clone(),
                launch_option_id: launch_option_id.filter(|id| !id.is_empty()),
            }));
        LaunchResult {
            ok: false,
            error: Some(error),
            started_at: None,
        }
    }

    pub(super) fn end_session(&self) {
        let Some(running) = self.state.lock().running.take() else {
            return;
        };
        let RunningSession {
            session_id,
            game_id,
            started_at,
        } = running;
        let ended_at = now();
        // Real sessions round to the nearest minute; the 6 s demo session counts as one so play time visibly changes.
        let elapsed = (parse_ms(&ended_at) - parse_ms(&started_at)) as f64;
        let minutes = (js_round(elapsed / 60_000.0) as i64).max(1);
        if let Some(session) = self
            .state
            .lock()
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
        {
            session.ended_at = Some(ended_at.clone());
            session.minutes = minutes;
        }
        let title = self.change_game(&game_id, |game| {
            game.playtime_minutes += minutes;
            game.title.clone()
        });
        log(&format!(
            "session for {} ended after {minutes} min",
            title.as_deref().unwrap_or(&game_id)
        ));
        self.emitter
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: game_id.clone(),
                started_at,
                ended_at,
                minutes,
            }));
        self.library_changed(LibraryChangedReason::Session, Some(vec![game_id]));
    }

    /// The running game's title as "is still running" names it; `None` when nothing runs.
    pub(super) fn still_running(&self) -> Option<String> {
        let id = self.running_game_id()?;
        let title = self.game(&id).map(|game| game.title);
        Some(format!(
            "{} is still running. Close it before launching another game.",
            title.as_deref().unwrap_or("Another game")
        ))
    }

    /// The title of the running game (Steam DLC asks); `None` when nothing runs.
    pub(super) fn running_title(&self) -> Option<String> {
        let id = self.running_game_id()?;
        Some(
            self.game(&id)
                .map_or_else(|| "A game".to_string(), |game| game.title),
        )
    }

    /// The parts' `startSession`: why the game cannot start, or `None` once its session runs.
    pub(super) fn start_session(self: &Arc<Self>, game_id: &str) -> Option<String> {
        if self.game(game_id).is_none() {
            return Some("Unknown game".to_string());
        }
        if let Some(refusal) = self.still_running() {
            return Some(refusal);
        }
        self.begin_session(game_id);
        None
    }

    /// A play session of the game from now (launch_game, and a recompilation started from the game's page).
    pub(super) fn begin_session(self: &Arc<Self>, game_id: &str) -> String {
        let started_at = now();
        let session_id = short_id("s", &format!("{game_id}:{started_at}"));
        self.state.lock().sessions.push(PlaySession {
            id: session_id.clone(),
            game_id: game_id.to_string(),
            started_at: started_at.clone(),
            ..Default::default()
        });
        self.change_game(game_id, |game| {
            game.last_played = Some(started_at.clone());
            game.play_count += 1;
        });
        self.emitter
            .emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: game_id.to_string(),
                started_at: started_at.clone(),
            }));
        self.library_changed(
            LibraryChangedReason::Session,
            Some(vec![game_id.to_string()]),
        );
        self.state.lock().running = Some(RunningSession {
            session_id,
            game_id: game_id.to_string(),
            started_at: started_at.clone(),
        });
        let mock = self.clone();
        rt::set_timeout(SESSION_MS, move || mock.end_session());
        started_at
    }

    /// As the core's add_synced_sessions: each new session (by id) counted once in its game; one of a store whose
    /// account total this copy reads already (the same store) adds no minutes.
    pub(super) fn take_sessions(&self, host_id: &str, list: Vec<PlaySession>) {
        let mut touched: Vec<String> = Vec::new();
        for s in list {
            let known = self.state.lock().sessions.iter().any(|x| x.id == s.id);
            if known || s.ended_at.as_deref().unwrap_or_default().is_empty() {
                continue;
            }
            let counted = self.change_game(&s.game_id, |game| {
                let same_store = s
                    .store
                    .as_deref()
                    .is_some_and(|store| !store.is_empty() && store == game.source.as_str());
                if !same_store {
                    game.playtime_minutes += s.minutes;
                }
                game.play_count += 1;
                // ISO times: text order is time order.
                if game
                    .last_played
                    .as_ref()
                    .is_none_or(|last| s.started_at > *last)
                {
                    game.last_played = Some(s.started_at.clone());
                }
            });
            if counted.is_none() {
                continue;
            }
            touched.push(s.game_id.clone());
            self.state.lock().sessions.push(PlaySession {
                from: Some(host_id.to_string()),
                synced_at: Some(now()),
                ..s
            });
        }
        if !touched.is_empty() {
            log(&format!(
                "play time taken from {host_id}: {} sessions",
                touched.len()
            ));
            self.library_changed(LibraryChangedReason::Session, Some(touched));
        }
    }

    /// The streaming mock's `addGame`: a ROM downloaded from another PC.
    pub(super) fn add_downloaded_game(&self, game: Game) {
        let id = game.id.clone();
        self.games.lock().insert(id.clone(), game.clone());
        self.register_platform_for(&game);
        self.library_changed(LibraryChangedReason::Scan, Some(vec![id]));
    }

    // --- system ---------------------------------------------------------------------

    pub(super) fn system_status(&self) -> SystemStatus {
        let uptime_minutes = (rt::date_now() - self.started_at_ms).div_euclid(60_000);
        let system = self.state.lock().system.clone();
        SystemStatus {
            battery: Some(SystemStatusBattery {
                present: true,
                percent: (BATTERY_AT_START - uptime_minutes).max(5) as f64,
                charging: false,
            }),
            network: system.network,
            bluetooth: system.bluetooth,
            volume: Some(system.volume),
            brightness: Some(system.brightness),
            power_mode: Some(system.power_mode),
            updated_at: now(),
        }
    }

    pub(super) fn push_status(&self) {
        self.emitter
            .emit(PlayOutEvent::SystemStatus(self.system_status()));
    }

    pub(super) fn start_status_ticker(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if state.status_timer.is_none() {
            let mock = self.clone();
            state.status_timer = Some(rt::set_interval(STATUS_INTERVAL_MS, move || {
                mock.push_status();
            }));
        }
    }

    pub(super) fn stop_status_ticker_when_idle(&self) {
        if self.emitter.listener_count(PlayOutEventName::SystemStatus) == 0 {
            let timer = self.state.lock().status_timer.take();
            rt::clear_interval(timer);
        }
    }

    pub(super) fn perf_sample(&self) -> PerfSample {
        let t = (rt::date_now() - self.started_at_ms) as f64 / 1000.0;
        let wave =
            |period_seconds: f64, phase: f64| ((t / period_seconds) * 2.0 * PI + phase).sin();
        PerfSample {
            cpu_percent: Some(js_round(
                14.0 + 6.0 * wave(37.0, 0.0) + 3.0 * wave(7.0, 1.0),
            )),
            memory_used_mb: Some(js_round(6400.0 + 220.0 * wave(53.0, 0.0))),
            memory_total_mb: Some(16310.0),
            gpu_percent: Some(js_round(6.0 + 4.0 * wave(23.0, 2.0)).max(0.0)),
            updated_at: now(),
        }
    }

    // --- store accounts -------------------------------------------------------------

    pub(super) fn account_list(&self) -> Vec<AccountStatus> {
        let state = self.state.lock();
        STORE_SOURCES
            .iter()
            .filter_map(|id| state.accounts.get(&id.as_store()?).cloned())
            .collect()
    }

    pub(super) fn emit_accounts(&self) {
        self.emitter
            .emit(PlayOutEvent::AccountsChanged(self.account_list()));
    }

    pub(super) fn require_account(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.state
            .lock()
            .accounts
            .get(&source)
            .cloned()
            .ok_or_else(|| ApiError::new(format!("Unknown store {source}")))
    }

    /// Change a store's account in place and return it.
    pub(super) fn change_account(
        &self,
        source: StoreSourceId,
        change: impl FnOnce(&mut AccountStatus),
    ) -> ApiResult<AccountStatus> {
        if let Some(account) = self.state.lock().accounts.get_mut(&source) {
            change(account);
        }
        self.require_account(source)
    }

    /// The core's `merge_owned`: the fixture games of `source` become owned library records (existing ones keep their
    /// state and gain `owned`); games the account no longer lists lose `owned` and are dropped when they existed only
    /// because of the account. Returns the counts the importer reports.
    fn merge_owned(&self, source: StoreSourceId, owned: Vec<Game>) -> MergeCounts {
        let listed: HashSet<String> = owned.iter().map(|g| g.id.clone()).collect();
        let imported = owned.len() as i64;
        let mut added = 0;
        let mut removed = 0;
        let mut changed = false;
        for mut g in owned {
            let existing =
                self.change_game(&g.id, |existing| existing.owned.replace(true) == Some(true));
            match existing {
                Some(was_owned) => changed |= !was_owned,
                None => {
                    g.added_at = now();
                    self.games.lock().insert(g.id.clone(), g.clone());
                    self.register_platform_for(&g);
                    added += 1;
                    changed = true;
                }
            }
        }
        self.games.lock().retain(|id, g| {
            if g.source != SourceId::from(source) || g.owned != Some(true) || listed.contains(id) {
                return true;
            }
            g.owned = Some(false);
            changed = true;
            let has_dir = g.install_dir.as_deref().is_some_and(|dir| !dir.is_empty());
            let only_owned = !g.installed && !has_dir && g.play_count == 0;
            if only_owned {
                removed += 1;
            }
            !only_owned
        });
        if changed {
            self.library_changed(LibraryChangedReason::Import, None);
        }
        MergeCounts {
            imported,
            added,
            removed,
        }
    }

    /// Signing out: the account lists no games any more.
    pub(super) fn forget_owned(&self, source: StoreSourceId) {
        self.merge_owned(source, Vec::new());
    }

    pub(super) async fn import_one(
        &self,
        source: StoreSourceId,
    ) -> ApiResult<ImportOwnedResultSource> {
        let account = self.require_account(source)?;
        let refused = |error: Option<String>| ImportOwnedResultSource {
            id: source,
            imported: 0,
            added: 0,
            removed: 0,
            error,
        };
        if !account.supported {
            return Ok(refused(account.reason));
        }
        if !account.signed_in {
            return Ok(refused(Some("Not signed in".to_string())));
        }
        self.change_account(source, |account| {
            account.importing = true;
            account.error = None;
        })?;
        self.emit_accounts();
        rt::sleep_ms(IMPORT_MS).await;
        let counts = self.merge_owned(source, owned_games(source));
        self.change_account(source, |account| {
            account.importing = false;
            account.last_import_at = Some(now());
            account.last_import_count = Some(counts.imported);
        })?;
        self.emit_accounts();
        log(&format!(
            "import of {}: {} owned, +{} / -{}",
            SOURCE_NAMES[&SourceId::from(source)],
            counts.imported,
            counts.added,
            counts.removed
        ));
        Ok(ImportOwnedResultSource {
            id: source,
            imported: counts.imported,
            added: counts.added,
            removed: counts.removed,
            error: None,
        })
    }

    pub(super) fn import_in_background(self: &Arc<Self>, source: StoreSourceId) {
        let mock = self.clone();
        start(async move {
            if let Err(err) = mock.import_one(source).await {
                report_error(&err);
            }
        });
    }

    // --- H.L.T.B. times ---------------------------------------------------------------

    /// The core's H.L.T.B. sort lookups, played out: the games without times are "looked up" one at a time (about half
    /// get times derived from their id, the rest are recorded as HLTB having no match), with 'hltb:progress' and
    /// 'library:changed' every few games. One run at a time; stop_hltb_times stops it after the game in progress, and
    /// a refresh after a stop starts a new run once that one is through. Due games: the core's rule
    /// (shared hltb_time.rs).
    pub(super) fn hltb_run(self: &Arc<Self>) -> HltbRun {
        let (run, generation, previous) = {
            let mut state = self.state.lock();
            if let Some((_, current)) = &state.hltb_run {
                if state.hltb_run_generation == state.hltb_generation {
                    return current.clone();
                }
            }
            state.hltb_runs += 1;
            state.hltb_run_generation = state.hltb_generation;
            (
                state.hltb_runs,
                state.hltb_generation,
                state.hltb_run.take().map(|(_, run)| run),
            )
        };
        let mock = self.clone();
        let next: HltbRun = async move {
            if let Some(previous) = previous {
                previous.await;
            }
            mock.hltb_look_up_due(generation).await;
            let mut state = mock.state.lock();
            if state.hltb_run.as_ref().is_some_and(|(id, _)| *id == run) {
                state.hltb_run = None;
            }
        }
        .boxed()
        .shared();
        self.state.lock().hltb_run = Some((run, next.clone()));
        // A promise runs whether or not somebody awaits it.
        rt::spawn_detached(next.clone());
        next
    }

    async fn hltb_look_up_due(&self, generation: i64) {
        let stopped = || self.state.lock().hltb_generation != generation;
        let at = rt::date_now();
        let due: Vec<(String, String)> = self
            .games
            .lock()
            .values()
            .filter(|g| hltb_times_due(g, at, HLTB_MOCK_MISS_RETRY_MS))
            .map(|g| (g.id.clone(), g.title.clone()))
            .collect();
        if due.is_empty() || stopped() {
            return;
        }
        let total = due.len() as i64;
        let mut batch: Vec<String> = Vec::new();
        for (index, (id, title)) in due.into_iter().enumerate() {
            if stopped() {
                break;
            }
            self.hltb_progress(HltbProgress {
                done: index as i64,
                total,
                current: Some(title),
                source: Some(HltbProgressSource::Sort),
            });
            rt::sleep_ms(HLTB_MOCK_STEP_MS).await;
            let seed = id_seed(&id, 11);
            let found = seed % 2 == 0;
            let at = now();
            self.change_game(&id, |game| {
                game.metadata.hltb = Some(if found {
                    GameMetadataHltb {
                        main: Some(f64::from(2 + seed % 60)),
                        extra: Some(f64::from(4 + seed % 90)),
                        rules: Some(5),
                        updated_at: Some(at),
                        ..Default::default()
                    }
                } else {
                    GameMetadataHltb {
                        missed_at: Some(at),
                        rules: Some(5),
                        ..Default::default()
                    }
                });
            });
            if found {
                batch.push(id);
            }
            if batch.len() >= 3 {
                let ids = std::mem::take(&mut batch);
                self.library_changed(LibraryChangedReason::Metadata, Some(ids));
            }
        }
        if !batch.is_empty() {
            self.library_changed(LibraryChangedReason::Metadata, Some(batch));
        }
        self.hltb_progress(HltbProgress {
            done: 0,
            total: 0,
            current: None,
            source: Some(HltbProgressSource::Sort),
        });
    }
}
