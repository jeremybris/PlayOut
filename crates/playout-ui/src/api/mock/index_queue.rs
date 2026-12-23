//! Part of the port of index.ts (see mod.rs): the fake background installs and the install queue they wait in (store
//! installs and ROM downloads from another PC, one at a time, like the core's).

use std::sync::Arc;

use playout_shared::api::ApiResult;
use playout_shared::types::{
    Game, InstallProgress, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource,
    InstallQueueEntryState, InstallState, LaunchSpec, LibraryChangedReason, PlayOutEvent, SourceId,
    StoreSourceId, TrackingSpec,
};

use super::accounts::{install_dir_for, launch_uri, owned_game_bytes};
use super::data::SOURCE_NAMES;
use super::{js_round, log, now, Mock, TrackedInstall, INSTALL_MS, INSTALL_TICK_MS};
use crate::lib::library::display_title;
use crate::rt;

fn store_name(source: StoreSourceId) -> &'static str {
    SOURCE_NAMES[&SourceId::from(source)]
}

fn share_of(bytes_total: Option<i64>, percent: f64) -> Option<i64> {
    bytes_total.map(|total| js_round(total as f64 * percent / 100.0) as i64)
}

/// A store game's entry. Only store games are queued this way.
pub(super) fn queue_entry(game: &Game, state: InstallQueueEntryState) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game.id.clone(),
        title: display_title(game).to_string(),
        kind: InstallQueueEntryKind::Store,
        source: game
            .source
            .as_store()
            .map_or(InstallQueueEntrySource::Host, InstallQueueEntrySource::from),
        from: SOURCE_NAMES[&game.source].to_string(),
        state,
        added_at: now(),
        waiting_for: None,
        paused: None,
    }
}

pub(super) fn rom_queue_entry(
    game_id: &str,
    title: &str,
    host_name: &str,
    state: InstallQueueEntryState,
) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game_id.to_string(),
        title: title.to_string(),
        kind: InstallQueueEntryKind::HostRom,
        source: InstallQueueEntrySource::Host,
        from: host_name.to_string(),
        state,
        added_at: now(),
        waiting_for: None,
        paused: None,
    }
}

impl Mock {
    // --- background installs -----------------------------------------------------------

    fn emit_install(&self, progress: InstallProgress) {
        self.emitter.emit(PlayOutEvent::InstallProgress(progress));
    }

    fn finish_install(self: &Arc<Self>, tracked: TrackedInstall) {
        let id = tracked.progress.game_id.clone();
        self.change_game(&id, |game| {
            if let Some(store) = game.source.as_store() {
                let install_dir = install_dir_for(store, &game.title);
                game.installed = true;
                game.install_dir = Some(install_dir.clone());
                game.launch = LaunchSpec::Uri {
                    uri: launch_uri(store, &game.external_id),
                };
                game.tracking = TrackingSpec::InstallDir { install_dir };
            }
        });
        // The real tracker ends when the confirming scan reports the game installed: same order of events here.
        self.library_changed(LibraryChangedReason::Scan, Some(vec![id.clone()]));
        let mut progress = tracked.progress;
        progress.state = InstallState::Done;
        progress.percent = Some(100.0);
        progress.updated_at = now();
        if progress.bytes_total.is_some() {
            progress.bytes_done = progress.bytes_total;
        }
        self.state.lock().installs.shift_remove(&id);
        self.emit_install(progress);
        let game = self.game(&id);
        log(&format!(
            "install of {} finished",
            game.as_ref()
                .map_or(id.as_str(), |game| game.title.as_str())
        ));
        self.leave_queue(&id);
        // Steam installed every owned DLC; the ones turned off at install time are removed now.
        if let Some(game) = game {
            self.parts().steam_dlc.installed(&game);
        }
    }

    fn tick_install(self: &Arc<Self>, game_id: &str) {
        let Some(mut tracked) = self.state.lock().installs.get(game_id).cloned() else {
            return;
        };
        if rt::date_now() >= tracked.hold_until {
            let percent = tracked.progress.percent.unwrap_or(0.0);
            let step = 100.0 * INSTALL_TICK_MS as f64 / INSTALL_MS as f64;
            let next = (percent + step).min(100.0);
            if next >= 100.0 {
                self.finish_install(tracked);
                return;
            }
            let from = store_name(tracked.progress.source);
            let (state, message) = if next < 92.0 {
                (
                    InstallState::Downloading,
                    format!("Installing through {from}…"),
                )
            } else {
                (
                    InstallState::Installing,
                    format!("Finishing the install in {from}…"),
                )
            };
            let progress = &mut tracked.progress;
            progress.state = state;
            progress.percent = Some(js_round(next));
            progress.bytes_done = share_of(progress.bytes_total, next);
            progress.message = Some(message);
            progress.updated_at = now();
            let progress = progress.clone();
            if let Some(kept) = self.state.lock().installs.get_mut(game_id) {
                kept.progress = progress.clone();
            }
            self.emit_install(progress);
        }
        self.schedule_tick(game_id);
    }

    /// The install's next tick (none when it is no longer tracked).
    fn schedule_tick(self: &Arc<Self>, game_id: &str) {
        let mut state = self.state.lock();
        let Some(tracked) = state.installs.get_mut(game_id) else {
            return;
        };
        let mock = self.clone();
        let id = game_id.to_string();
        let timer = rt::set_timeout(INSTALL_TICK_MS, move || mock.tick_install(&id));
        // A listener of the last progress event may have started the install again: only one ticker stays.
        rt::clear_timeout(tracked.timer.replace(timer));
    }

    /// Stop tracking an install; false when it was not tracked.
    fn drop_install(&self, game_id: &str) -> bool {
        let tracked = self.state.lock().installs.shift_remove(game_id);
        if let Some(tracked) = &tracked {
            rt::clear_timeout(tracked.timer);
        }
        tracked.is_some()
    }

    /// Start (or restart at `percent`) the fake download of an owned game. Xbox installs expose no byte counts.
    pub(super) fn start_install(self: &Arc<Self>, game: &Game, percent: f64, hold_ms: i64) {
        let Some(source) = game.source.as_store() else {
            return;
        };
        self.drop_install(&game.id);
        let bytes_total = owned_game_bytes(&game.id);
        let started_at = now();
        let started = percent > 0.0;
        let from = store_name(source);
        let progress = InstallProgress {
            game_id: game.id.clone(),
            source,
            state: if started {
                InstallState::Downloading
            } else {
                InstallState::Starting
            },
            percent: (bytes_total.is_some() || started).then_some(percent),
            bytes_total,
            bytes_done: share_of(bytes_total, percent),
            message: Some(if started {
                format!("Installing through {from}…")
            } else {
                format!("Confirm the install in {from}")
            }),
            stalled: None,
            updated_at: started_at.clone(),
            started_at,
        };
        self.state.lock().installs.insert(
            game.id.clone(),
            TrackedInstall {
                progress: progress.clone(),
                hold_until: rt::date_now() + hold_ms,
                timer: None,
            },
        );
        self.emit_install(progress);
        self.schedule_tick(&game.id);
    }

    // --- install queue ----------------------------------------------------------------

    pub(super) fn emit_queue(&self) {
        let queue = self.state.lock().queue.clone();
        self.emitter.emit(PlayOutEvent::InstallsQueue(queue));
    }

    fn queued(&self, game_id: &str) -> Option<InstallQueueEntry> {
        let state = self.state.lock();
        state.queue.iter().find(|e| e.game_id == game_id).cloned()
    }

    pub(super) fn active_entry(&self) -> Option<InstallQueueEntry> {
        let state = self.state.lock();
        state
            .queue
            .iter()
            .find(|e| e.state == InstallQueueEntryState::Active)
            .cloned()
    }

    /// Start the queue's first entry; false when it cannot start any more (installed meanwhile, host gone).
    fn start_entry(self: &Arc<Self>, entry: &InstallQueueEntry) -> bool {
        if entry.kind == InstallQueueEntryKind::HostRom {
            return self.parts().streaming.rom.start(&entry.game_id, None);
        }
        let Some(game) = self.game(&entry.game_id).filter(|game| !game.installed) else {
            return false;
        };
        self.start_install(&game, 0.0, 0);
        true
    }

    /// With nothing active, start the first waiting game that is not paused (it moves to the front: the active entry
    /// is listed first). Like the core's queue: a game that got installed meanwhile (or left the library, or whose
    /// host went) is skipped and leaves. Does not emit.
    fn start_next(self: &Arc<Self>) {
        if self.active_entry().is_some() {
            return;
        }
        loop {
            let entry = {
                let mut state = self.state.lock();
                let Some(index) = state.queue.iter().position(|e| {
                    e.state == InstallQueueEntryState::Waiting && e.paused != Some(true)
                }) else {
                    return;
                };
                let mut entry = state.queue.remove(index);
                entry.state = InstallQueueEntryState::Active;
                state.queue.insert(0, entry.clone());
                entry
            };
            if self.start_entry(&entry) {
                return;
            }
            let mut state = self.state.lock();
            if !state.queue.is_empty() {
                state.queue.remove(0);
            }
        }
    }

    /// Drop a game from the queue; when it was the active one, the next waiting game starts.
    pub(super) fn leave_queue(self: &Arc<Self>, game_id: &str) {
        let Some(entry) = self.queued(game_id) else {
            return;
        };
        self.state.lock().queue.retain(|e| e.game_id != game_id);
        if entry.state == InstallQueueEntryState::Active {
            self.start_next();
        }
        self.emit_queue();
    }

    /// A host was unpaired. Its waiting ROM downloads can never start: they leave the queue (the active one ended as
    /// cancelled).
    pub(super) fn host_removed(self: &Arc<Self>, host_id: &str) {
        let prefix = format!("remote:{host_id}:");
        let gone: Vec<String> = self
            .state
            .lock()
            .queue
            .iter()
            .filter(|e| e.kind == InstallQueueEntryKind::HostRom && e.game_id.starts_with(&prefix))
            .map(|e| e.game_id.clone())
            .collect();
        for game_id in gone {
            self.leave_queue(&game_id);
        }
    }

    /// Change the game's entry where it stands.
    fn change_entry(&self, game_id: &str, change: impl FnOnce(&mut InstallQueueEntry)) {
        let mut state = self.state.lock();
        if let Some(entry) = state.queue.iter_mut().find(|e| e.game_id == game_id) {
            change(entry);
        }
    }

    /// Pause one queued game (the core's pause_install): a waiting one is only marked; the active ROM download from
    /// another PC stops keeping what it has, waits paused at the front of the waiting games, and the next one starts;
    /// the active store install stays active, marked paused (the store keeps downloading until paused there). No emit.
    pub(super) fn pause_entry(self: &Arc<Self>, game_id: &str) {
        let Some(entry) = self.queued(game_id).filter(|e| e.paused != Some(true)) else {
            return;
        };
        let active = entry.state == InstallQueueEntryState::Active;
        if active && entry.kind == InstallQueueEntryKind::HostRom {
            self.parts().streaming.rom.pause(game_id);
            self.change_entry(game_id, |e| {
                e.state = InstallQueueEntryState::Waiting;
                e.paused = Some(true);
            });
            self.start_next();
            return;
        }
        if active {
            log(&format!(
                "paused {}: opened the downloads page of {}",
                entry.title, entry.from
            ));
        }
        self.change_entry(game_id, |e| e.paused = Some(true));
    }

    /// Resume one paused game: it downloads in its turn (now, when nothing is active). No emit.
    pub(super) fn resume_entry(self: &Arc<Self>, game_id: &str) {
        if self
            .queued(game_id)
            .is_none_or(|entry| entry.paused != Some(true))
        {
            return;
        }
        // Like the core: a game that is not paused has no `paused` field at all.
        self.change_entry(game_id, |e| e.paused = None);
        self.start_next();
    }

    /// Queue a ROM download from another PC: it starts now when nothing downloads, else it waits its turn (a game
    /// already queued stays where it is). Refusals (not a ROM, no ROM folder) are errors before anything is queued, as
    /// the core's are.
    pub(super) fn queue_rom_download(self: &Arc<Self>, game_id: &str) -> ApiResult<()> {
        let rom = self.parts().streaming.rom.check(game_id)?;
        if self.queued(game_id).is_some() {
            return Ok(());
        }
        let entry = |state| rom_queue_entry(game_id, &rom.title, &rom.host_name, state);
        if let Some(active) = self.active_entry() {
            let waiting = entry(InstallQueueEntryState::Waiting);
            self.state.lock().queue.push(waiting);
            self.emit_queue();
            log(&format!(
                "download {}: queued behind {}",
                rom.title, active.title
            ));
            return Ok(());
        }
        // PORT-NOTE: as in the original, starting with nothing active replaces the queue (paused entries included).
        let active = entry(InstallQueueEntryState::Active);
        self.state.lock().queue = vec![active];
        self.emit_queue();
        if !self.parts().streaming.rom.start(game_id, None) {
            self.leave_queue(game_id);
        }
        Ok(())
    }

    /// Take a game out of the queue: a waiting one just leaves; the active one stops and the next starts.
    pub(super) fn remove_from_queue(self: &Arc<Self>, game_id: &str) {
        if let Some(entry) = self
            .queued(game_id)
            .filter(|e| e.kind == InstallQueueEntryKind::HostRom)
        {
            // Cancelling ends the download, which leaves the queue (download_ended) and starts the next. A paused one
            // drops what it had kept.
            let rom = &self.parts().streaming.rom;
            if entry.state == InstallQueueEntryState::Active {
                rom.cancel(game_id);
            } else {
                rom.discard(game_id);
            }
            self.leave_queue(game_id);
            return;
        }
        if self.drop_install(game_id) {
            log(&format!("stopped tracking the install of {game_id}"));
        }
        self.leave_queue(game_id);
    }
}
