//! The hosts' games on this PC: the remote library, what is copied over from the hosts (metadata, art, missing updates
//! and DLC), and the Emulation folder sync with them.

use super::host::{emulator_system, in_area, is_updates_entry};
use super::*;

/// The catch-up fetch in progress: its game, and how to stop it (`drop_parts`: its .part files go too).
pub(super) struct UpdatesFetch {
    pub game_id: String,
    pub ac: CancellationToken,
    pub drop_parts: AtomicBool,
}

/// What the catch-up remembers across restarts (userData/streaming/updates-catch-up.json), so a start neither checks
/// every game against its host at once nor brings back an update the user deleted: when each (game of this PC, host,
/// host game) was last checked, and per game of this PC the host's files (paths on the wire, lower case) that it already
/// had or fetched once.
#[derive(Clone, Default, Serialize)]
pub(super) struct UpdatesMemory {
    pub checked: IndexMap<String, i64>,
    pub known: IndexMap<String, Vec<String>>,
}

/// How a look for one game's missing updates ended: `Stopped` is not recorded, so it is made again later.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdatesOutcome {
    Done,
    Failed,
    /// The host cannot reach its games' files yet: nothing is recorded, a later refresh looks again.
    NotReady,
    Stopped,
}

/// The game of this PC a line of UpdatesMemory.checked is of.
fn checked_game(key: &str) -> &str {
    key.split('|').next().unwrap_or_default()
}

/// Something to bring over from a host, by the name the progress shows.
struct SyncTask {
    label: String,
    run: BoxFuture<'static, anyhow::Result<()>>,
}

/// The host's files as rom_transfer.rs takes them.
pub(super) fn listed_files(list: RomFileList) -> Vec<RomFile> {
    list.files
        .into_iter()
        .map(|f| RomFile {
            path: f.path,
            size: i64::try_from(f.size).unwrap_or(i64::MAX),
            mtime_ms: f.mtime_ms.map(|t| t as i64),
        })
        .collect()
}

pub(super) fn total_size<'a>(files: impl IntoIterator<Item = &'a RomFile>) -> i64 {
    files
        .into_iter()
        .fold(0i64, |sum, f| sum.saturating_add(f.size))
}

/// The host's metadata this PC's copy lacks (empty fields only: nothing of this PC's is replaced). Empty: nothing.
fn metadata_gaps(mine: &GameMetadata, theirs: &GameMetadata) -> Map<String, Value> {
    let fields = |metadata: &GameMetadata| match serde_json::to_value(metadata) {
        Ok(Value::Object(fields)) => fields,
        _ => Map::new(),
    };
    let (mine, theirs) = (fields(mine), fields(theirs));
    let mut out = Map::new();
    for (key, value) in &theirs {
        // Achievement counts are each PC's own (its accounts): never taken as this PC's.
        if matches!(key.as_str(), "sources" | "updatedAt" | "achievements") {
            continue;
        }
        // An IGDB score comes with the review scores sync (exchange_review_scores), dated and keyed for this PC's copy;
        // a Game Mag Ratings score is read by this PC itself (the same public data, its own marker).
        let review_source = value.get("source").and_then(Value::as_str);
        if key == "reviewScore" && matches!(review_source, Some("igdb" | "gmr")) {
            continue;
        }
        let empty = match mine.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::String(have)) => have.is_empty(),
            Some(Value::Array(have)) => have.is_empty(),
            Some(_) => false,
        };
        if empty {
            out.insert(key.clone(), value.clone());
        }
    }
    // The host's match ids (IGDB, SteamGridDB...) help this PC's own lookups; its art bookkeeping does not.
    let have = |key: &str| {
        mine.get("sources")
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    };
    let ids: Map<String, Value> = theirs
        .get("sources")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        // RetroAchievements' id or "none" is of the host's own ROM file (its hash), not this PC's.
        .filter(|(key, _)| {
            !key.contains(':') && *key != "user-match" && *key != "retroachievements" && !have(key)
        })
        .map(|(key, id)| (key.clone(), id.clone()))
        .collect();
    if !ids.is_empty() {
        out.insert("sources".to_string(), Value::Object(ids));
    }
    out
}

/// The art kinds a game of this PC lacks (none of the user's own art is replaced).
fn lacks(game: &Game, kind: &str) -> bool {
    let media = &game.media;
    let (own, kind) = match kind {
        "cover" => (&media.cover, MediaKind::Cover),
        "hero" => (&media.hero, MediaKind::Hero),
        "logo" => (&media.logo, MediaKind::Logo),
        "icon" => (&media.icon, MediaKind::Icon),
        // A screenshot.
        _ => return media.screenshots.as_ref().map_or(true, Vec::is_empty),
    };
    let set = |url: Option<&String>| url.is_some_and(|url| !url.is_empty());
    let custom = game.user.custom_media.as_ref().and_then(|m| m.get(&kind));
    !set(own.as_ref()) && !set(custom)
}

/// An image of the kind `kind` ('cover', 'screenshot3') as import_from_host takes it.
fn host_art(kind: &str, file: PathBuf) -> HostArt {
    let (kind, index) = match kind {
        "cover" => (HostArtKind::Cover, None),
        "hero" => (HostArtKind::Hero, None),
        "logo" => (HostArtKind::Logo, None),
        "icon" => (HostArtKind::Icon, None),
        other => {
            let index = other
                .strip_prefix("screenshot")
                .and_then(|n| n.parse().ok());
            (HostArtKind::Screenshot, index)
        }
    };
    HostArt { kind, file, index }
}

/// `name.replace(/\.[^.]+$/, '')`
fn without_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() => stem,
        _ => name,
    }
}

/// The names in a folder; none when it cannot be read.
async fn names_in(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return names;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    names
}

async fn cached_media(dir: &Path, stem: &str) -> Option<PathBuf> {
    let start = format!("{stem}.");
    names_in(dir)
        .await
        .into_iter()
        .find(|n| n.starts_with(&start) && !n.ends_with(".tmp"))
        .map(|n| dir.join(n))
}

/// Removes the cached files of one image (`base`: every revision of it) other than `keep`.
async fn drop_other_media(dir: &Path, base: &str, keep: &Path) {
    let start = format!("{base}.");
    for name in names_in(dir).await {
        let file = dir.join(&name);
        if name.starts_with(&start) && !name.ends_with(".tmp") && file != keep {
            let _ = tokio::fs::remove_file(file).await;
        }
    }
}

/// The type of a host's image as a file extension; None for a type the media proxy refuses.
fn image_ext(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let mime = mime.to_lowercase();
    IMAGE_EXT
        .iter()
        .find(|(known, _)| *known == mime)
        .map(|(_, ext)| *ext)
}

fn emulation_status(state: EmulationSyncStatusState) -> EmulationSyncStatus {
    EmulationSyncStatus {
        state,
        last_sync: None,
        done: None,
        total: None,
        message: None,
        last: None,
    }
}

impl Inner {
    // --- the Emulation folder sync, client side -----------------------------------------------------------------------

    fn set_emu_status(self: &Arc<Self>, host_id: &str, mut next: EmulationSyncStatus) {
        {
            let mut st = self.state();
            if let Some(before) = st.emu_status.remove(host_id) {
                next.last_sync = next.last_sync.or(before.last_sync);
                next.last = next.last.or(before.last);
            }
            st.emu_status.insert(host_id.to_string(), next);
        }
        self.emit_status();
    }

    fn set_emu_message(
        self: &Arc<Self>,
        host_id: &str,
        state: EmulationSyncStatusState,
        text: String,
    ) {
        let status = EmulationSyncStatus {
            message: Some(text),
            ..emulation_status(state)
        };
        self.set_emu_status(host_id, status);
    }

    /// The pass with a host that runs now, if any, stops.
    pub(super) fn abort_emulation_sync(&self) {
        if let Some(ac) = &self.state().emu_abort {
            ac.cancel();
        }
    }

    /// One pass with every reachable host, one host at a time; runs after each refresh that reached a host (every 5
    /// minutes), when the setting is turned on, and shortly after a game ends. Never while a game runs on this PC.
    pub(super) fn sync_emulation(self: &Arc<Self>) {
        if self.emulation_sync.is_none() {
            return;
        }
        {
            let mut st = self.state();
            if st.disposed || st.suspended || st.emu_holds > 0 {
                return;
            }
            if st.emu_running {
                st.emu_again = true;
                return;
            }
            st.emu_running = true;
        }
        let inner = self.clone();
        self.spawn(async move {
            if catch_panic_async(inner.run_emulation_sync()).await.is_err() {
                inner.log.warn("Emulation sync failed: it broke off");
                let mut st = inner.state();
                st.emu_abort = None;
                st.emu_host_id = None;
                st.emu_host_done.cancel();
            }
            let again = {
                let mut st = inner.state();
                st.emu_running = false;
                let again = st.emu_again && !st.disposed;
                if again {
                    st.emu_again = false;
                }
                again
            };
            if again {
                inner.sync_emulation();
            }
        });
    }

    /// A pass shortly after `ms` (a game just ended: its saves are written by then).
    pub(super) fn sync_emulation_soon(self: &Arc<Self>, ms: u64) {
        if self.emulation_sync.is_none() || self.state().disposed {
            return;
        }
        let timer = self.after(ms, |inner| {
            inner.state().emu_timer = None;
            inner.sync_emulation();
        });
        set_timer(&mut self.state().emu_timer, timer);
    }

    async fn run_emulation_sync(self: &Arc<Self>) {
        let on = || !self.asleep() && self.settings().streaming.sync_emulation;
        for h in self.reachable_hosts() {
            if !on() {
                return;
            }
            // Removed since the pass started: not synced (and nothing of it is written again).
            if self.stored_host(&h.id).is_none() {
                continue;
            }
            if self.deps.launcher.running().is_some() {
                self.set_emu_message(
                    &h.id,
                    EmulationSyncStatusState::Waiting,
                    tr!("mainStreaming.emuSync.gameRunningHere"),
                );
                continue;
            }
            let ac = CancellationToken::new();
            let finished = CancellationToken::new();
            {
                let mut st = self.state();
                st.emu_abort = Some(ac.clone());
                st.emu_host_id = Some(h.id.clone());
                st.emu_host_done = finished.clone();
            }
            let synced = self.sync_emulation_with(&h, &ac).await;
            let mut go_on = true;
            if let Err(err) = synced {
                if ac.is_cancelled() {
                    // Why it stopped decides what Settings shows: a game starting here waits; the setting turned off,
                    // the host removed, sleep or quitting show nothing of this pass.
                    if !on() || self.stored_host(&h.id).is_none() {
                        self.state().emu_status.remove(&h.id);
                        self.emit_status();
                        go_on = on();
                    } else {
                        self.set_emu_message(
                            &h.id,
                            EmulationSyncStatusState::Waiting,
                            tr!("mainStreaming.emuSync.stoppedGameStarted"),
                        );
                    }
                } else {
                    self.show_emulation_error(&h, &err);
                }
            }
            {
                let mut st = self.state();
                st.emu_abort = None;
                st.emu_host_id = None;
            }
            finished.cancel();
            if !go_on {
                return;
            }
        }
    }

    fn show_emulation_error(self: &Arc<Self>, h: &StoredHost, err: &anyhow::Error) {
        let code = err
            .downcast_ref::<HostRequestError>()
            .map_or("", |e| e.code.as_str());
        let waits = match code {
            "sync-off" => Some(tr!("mainStreaming.emuSync.syncOff", "name" => &h.name)),
            "busy" => Some(tr!("mainStreaming.emuSync.gameRunningThere", "name" => &h.name)),
            _ => None,
        };
        if let Some(text) = waits {
            self.set_emu_message(&h.id, EmulationSyncStatusState::Waiting, text);
            return;
        }
        self.set_emu_message(&h.id, EmulationSyncStatusState::Error, message(err));
        self.log.warn(format!(
            "Emulation sync with {} failed: {}",
            h.name,
            message(err)
        ));
    }

    async fn sync_emulation_with(
        self: &Arc<Self>,
        h: &StoredHost,
        ac: &CancellationToken,
    ) -> anyhow::Result<()> {
        let syncing = |done: i64, total: i64| EmulationSyncStatus {
            done: Some(done),
            total: Some(total),
            ..emulation_status(EmulationSyncStatusState::Syncing)
        };
        self.set_emu_status(&h.id, syncing(0, 0));
        let (conn, _) = self.reach(h).await?;
        let (Some(sync), Some(root)) = (&self.emulation_sync, self.emulation_root()) else {
            return Err(anyhow!("no Emulation folder"));
        };
        let scope = self.emulation_scope(&root);
        let (inner, host_id) = (Arc::downgrade(self), h.id.clone());
        let result = sync
            .sync_with_host(SyncWithHostOptions {
                host_id: h.id.clone(),
                transport: conn.emulation(),
                root,
                scope,
                signal: Some(ac.clone()),
                on_progress: Some(Arc::new(move |p: SyncProgress| {
                    if let Some(inner) = inner.upgrade() {
                        inner.set_emu_status(&host_id, syncing(p.done, p.total));
                    }
                })),
            })
            .await?;
        if !result.changed_here.is_empty() {
            self.emulation_files_changed(result.changed_here);
        }
        let moved = result.downloaded + result.uploaded + result.deleted;
        if moved != 0 || result.failed != 0 {
            self.log.info(format!(
                "Emulation sync with {}: {} copied here, {} sent, {} deleted, {} conflicts, {} failed",
                h.name,
                result.downloaded,
                result.uploaded,
                result.deleted,
                result.conflicts,
                result.failed
            ));
        }
        let status = EmulationSyncStatus {
            last_sync: Some(iso(self.now())),
            last: Some(EmulationSyncStatusLast {
                downloaded: result.downloaded,
                uploaded: result.uploaded,
                deleted: result.deleted,
                conflicts: result.conflicts,
                failed: result.failed,
            }),
            ..emulation_status(EmulationSyncStatusState::Synced)
        };
        self.set_emu_status(&h.id, status);
        Ok(())
    }

    // --- copying from the hosts ---------------------------------------------------------------------------------------

    /// The host game as its host offered it (checked), or None.
    fn host_game_of(&self, host_id: &str, host_game_id: &str) -> Option<HostGame> {
        let offer = self.offer_of(host_id)?;
        let raw = offer
            .iter()
            .find(|raw| raw.get("id").and_then(Value::as_str) == Some(host_game_id))?;
        sanitize_host_game(raw)
    }

    /// The host's offer in hand.
    pub(super) fn offer_of(&self, host_id: &str) -> Option<Offer> {
        let rt = self.state().runtimes.get(host_id).cloned()?;
        let offer = rt.lock().offer.clone();
        offer
    }

    /// Everything the hosts already have, brought over in the background as fast as the connection goes: first what
    /// this PC's own games lack that their copy on a host has (metadata and art, so they need no lookup on the
    /// internet), then every host-only game's art (covers first, so the cards fill in, then the rest). The metadata
    /// pipeline still looks up what no host has. Runs after each refresh that reached a host; one pass at a time.
    pub(super) fn sync_from_hosts(self: &Arc<Self>) {
        {
            let mut st = self.state();
            if st.disposed {
                return;
            }
            if st.syncing {
                st.sync_again = true;
                return;
            }
            st.syncing = true;
        }
        let inner = self.clone();
        self.spawn(async move {
            if catch_panic_async(inner.run_sync()).await.is_err() {
                inner
                    .log
                    .warn("copying from the hosts failed: it broke off");
            }
            let (disposed, again) = {
                let mut st = inner.state();
                st.syncing = false;
                let again = st.sync_again && !st.disposed;
                if again {
                    st.sync_again = false;
                }
                (st.disposed, again)
            };
            if !disposed {
                inner.emit_host_sync(0, 0, None);
            }
            if again {
                inner.sync_from_hosts();
            }
        });
    }

    fn emit_host_sync(&self, done: usize, total: usize, current: Option<String>) {
        self.deps
            .events
            .emit(PlayOutEvent::HostSyncProgress(ScreenshotsProgress {
                done: done as i64,
                total: total as i64,
                current,
            }));
    }

    // --- missing updates and DLC of games already downloaded ----------------------------------------------------------

    fn updates_memory_file(&self) -> PathBuf {
        self.deps.data_dir.join("updates-catch-up.json")
    }

    async fn load_updates_memory(&self) {
        if self.state().updates_memory.is_some() {
            return;
        }
        let mut memory = UpdatesMemory::default();
        // None yet, or unreadable: every game is checked once more.
        let raw = tokio::fs::read(self.updates_memory_file()).await.ok();
        let raw: Value = raw
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        let entries = |name: &str| raw.get(name).and_then(Value::as_object);
        for (key, at) in entries("checked").into_iter().flatten() {
            if let Some(at) = at.as_f64() {
                memory.checked.insert(key.clone(), at as i64);
            }
        }
        for (id, paths) in entries("known").into_iter().flatten() {
            if let Value::Array(paths) = paths {
                let paths = paths.iter().filter_map(Value::as_str).map(str::to_string);
                memory.known.insert(id.clone(), paths.collect());
            }
        }
        self.state().updates_memory.get_or_insert(memory);
    }

    /// Writes the memory (the games no longer in the library dropped), one write after another.
    fn save_updates_memory(self: &Arc<Self>) {
        let Some(memory) = self.state().updates_memory.clone() else {
            return;
        };
        // The library is asked without the state's lock held.
        let ids = memory.checked.keys().map(|key| checked_game(key));
        let gone: HashSet<&str> = ids
            .chain(memory.known.keys().map(String::as_str))
            .filter(|id| self.deps.library.get_game(id).is_none())
            .collect();
        let inner = self.clone();
        let mut st = self.state();
        let Some(memory) = &mut st.updates_memory else {
            return;
        };
        memory.known.retain(|id, _| !gone.contains(id.as_str()));
        memory
            .checked
            .retain(|key, _| !gone.contains(checked_game(key)));
        let text = match serde_json::to_vec(memory) {
            Ok(text) => text,
            Err(err) => {
                self.log
                    .warn(format!("updates and DLC catch-up: not saved: {err}"));
                return;
            }
        };
        let before = st.updates_memory_save.clone();
        st.updates_memory_save = self.share_done(async move {
            before.await;
            let file = inner.updates_memory_file();
            let saved = async {
                tokio::fs::create_dir_all(&inner.deps.data_dir).await?;
                let tmp = file.with_extension("json.tmp");
                tokio::fs::write(&tmp, text).await?;
                tokio::fs::rename(&tmp, &file).await
            }
            .await;
            if let Err(err) = saved {
                inner
                    .log
                    .warn(format!("updates and DLC catch-up: not saved: {err}"));
            }
        });
    }

    /// A PS3 / Switch / Xbox 360 ROM game this PC already has, which a host also has, gets the updates and DLC the host
    /// has for it and this PC lacks (a game downloaded before the host had them, or before PlayOut sent them along):
    /// after each refresh that reached a host, each such game at most once per UPDATES_CHECK_MS (a failed check again
    /// after UPDATES_RETRY_MS), UPDATES_CHECKS_PER_RUN games per refresh at most, in the background, one game at a
    /// time. Only what is missing comes: a file already here is never replaced, and one this PC had once (deleted
    /// since) is not fetched again. Nothing is ever deleted. It gives way to a download (stopped when one starts,
    /// resumed later), and a notice says what came ('streaming:updates').
    pub(super) fn fetch_missing_updates(self: &Arc<Self>) {
        if self.deps.emulation_dir.is_none() {
            return;
        }
        let mut st = self.state();
        if st.disposed || st.updates_run.is_some() {
            return;
        }
        let inner = self.clone();
        st.updates_run = Some(self.share_done(async move {
            if catch_panic_async(inner.run_missing_updates())
                .await
                .is_err()
            {
                inner
                    .log
                    .warn("updates and DLC from the hosts: the look for them broke off");
            }
            let mut st = inner.state();
            st.updates_run = None;
            st.updates_fetch = None;
        }));
    }

    async fn run_missing_updates(self: &Arc<Self>) {
        let Some(roms_root) = self.roms_root() else {
            return;
        };
        self.load_updates_memory().await;
        let mut checks = 0;
        // Hosts that said their ROM folder is not there yet: their other games are left for a later refresh.
        let mut not_ready: HashSet<String> = HashSet::new();
        let remote = self.state().remote.clone();
        for (game_id, infos) in &remote.also_on_host {
            let held = {
                let st = self.state();
                if st.disposed || !st.downloads.is_empty() {
                    return;
                }
                st.updates_held.get(game_id).copied()
            };
            if game_id.starts_with("remote:")
                || held.is_some_and(|at| self.now() - at < UPDATES_HOLD_MS)
            {
                continue;
            }
            let mine = self
                .deps
                .library
                .get_game(game_id)
                .filter(|g| g.source == SourceId::Rom && g.rom_removed.is_none());
            let Some(mine) = mine else {
                continue;
            };
            let Some(system_id) = emulator_system(&mine).filter(|id| UPDATES_SYSTEMS.contains(id))
            else {
                continue;
            };
            let there = format!("rom:{system_id}:");
            let info = infos.iter().find(|i| {
                self.is_online(&i.host_id)
                    && !not_ready.contains(&i.host_id)
                    && i.host_game_id.starts_with(&there)
            });
            let Some(info) = info else {
                continue;
            };
            let Some(h) = self.stored_host(&info.host_id).filter(|_| {
                self.host_game_of(&info.host_id, &info.host_game_id)
                    .is_some()
            }) else {
                continue;
            };
            let key = format!("{game_id}|{}|{}", info.host_id, info.host_game_id);
            let checked = {
                let st = self.state();
                let memory = st.updates_memory.as_ref();
                memory.and_then(|m| m.checked.get(&key).copied())
            };
            if checked.is_some_and(|at| self.now() - at < UPDATES_CHECK_MS) {
                continue;
            }
            // A few games per refresh: the host builds each game's whole file list for it.
            checks += 1;
            if checks > UPDATES_CHECKS_PER_RUN {
                return;
            }
            let outcome = self
                .fetch_updates_of(&mine, &h, &info.host_game_id, &roms_root)
                .await;
            let at = match outcome {
                // Stopped (a download started, the game is being deleted): not recorded, so it is checked again later.
                UpdatesOutcome::Stopped => return,
                UpdatesOutcome::NotReady => {
                    not_ready.insert(info.host_id.clone());
                    continue;
                }
                UpdatesOutcome::Done => self.now(),
                UpdatesOutcome::Failed => self.now() - UPDATES_CHECK_MS + UPDATES_RETRY_MS,
            };
            if let Some(memory) = &mut self.state().updates_memory {
                memory.checked.insert(key, at);
            }
            self.save_updates_memory();
        }
    }

    /// One game's missing updates and DLC from host `h` (see fetch_missing_updates). Never fails.
    async fn fetch_updates_of(
        self: &Arc<Self>,
        mine: &Game,
        h: &StoredHost,
        host_game_id: &str,
        roms_root: &Path,
    ) -> UpdatesOutcome {
        let run = Arc::new(UpdatesFetch {
            game_id: mine.id.clone(),
            ac: CancellationToken::new(),
            drop_parts: AtomicBool::new(false),
        });
        {
            let mut st = self.state();
            if st.disposed {
                return UpdatesOutcome::Stopped;
            }
            st.updates_fetch = Some(run.clone());
        }
        let title = display_title(mine);
        let fetched = self
            .fetch_updates(&run, &title, h, host_game_id, roms_root)
            .await;
        self.state().updates_fetch = None;
        match fetched {
            Ok(outcome) => outcome,
            Err(_) if run.ac.is_cancelled() => UpdatesOutcome::Stopped,
            Err(err) => {
                self.log.warn(format!(
                    "missing updates and DLC of {title} from {}: {}",
                    h.name,
                    message(&err)
                ));
                // A host gone offline, or whose files are not there yet, is asked again quietly; anything else (no room,
                // a refused file) is shown once. Nor is a game gone from the host any news for the copy here.
                let waits = not_ready_of(&err);
                if waits == Some(NotReady::Host) {
                    return UpdatesOutcome::NotReady;
                }
                let show =
                    !is_host_unreachable(&err) && waits.is_none() && !is_gone_there(&err) && {
                        let mut st = self.state();
                        !st.disposed && st.updates_failure_shown.insert(mine.id.clone())
                    };
                if show {
                    self.emit_updates(&title, h, 0, 0, Some(message(&err)));
                }
                UpdatesOutcome::Failed
            }
        }
    }

    fn emit_updates(
        &self,
        title: &str,
        h: &StoredHost,
        files: usize,
        bytes: i64,
        error: Option<String>,
    ) {
        self.deps
            .events
            .emit(PlayOutEvent::StreamingUpdates(StreamingUpdatesPayload {
                title: title.to_string(),
                host_name: h.name.clone(),
                files: files as i64,
                bytes,
                error,
            }));
    }

    async fn fetch_updates(
        self: &Arc<Self>,
        run: &Arc<UpdatesFetch>,
        title: &str,
        h: &StoredHost,
        host_game_id: &str,
        roms_root: &Path,
    ) -> anyhow::Result<UpdatesOutcome> {
        let (conn, _) = self.reach(h).await?;
        let list = conn.rom_files(host_game_id).await.map_err(listing_error)?;
        if run.ac.is_cancelled() {
            return Ok(UpdatesOutcome::Stopped);
        }
        // Only adds: a file already here is kept as it is (keep_existing), whatever its size or time.
        let areas: Vec<RomArea> = self
            .rom_areas()
            .await
            .into_iter()
            .map(|a| RomArea {
                keep_existing: Some(true),
                optional: Some(false),
                ..a
            })
            .collect();
        let mut known: IndexSet<String> = {
            let st = self.state();
            let memory = st.updates_memory.as_ref();
            let known = memory.and_then(|m| m.known.get(&run.game_id));
            known.into_iter().flatten().cloned().collect()
        };
        // The game itself, where this PC or the host has it installed in the PS3 HDD, is no update of it: it is
        // downloaded when asked for.
        let here = self
            .deps
            .library
            .get_game(&run.game_id)
            .map(|g| g.external_id);
        let there = self
            .host_game_of(&h.id, host_game_id)
            .map(|g| g.external_id);
        let whole_games: Vec<String> = [here, there]
            .into_iter()
            .flatten()
            .filter(|id| installed_ps3_folder(id).is_some())
            .collect();
        let mut want: Vec<RomFile> = Vec::new();
        for f in listed_files(list) {
            if !is_updates_entry(&f.path) || whole_games.iter().any(|own| in_area(&f.path, own)) {
                continue;
            }
            let Some(target) = rom_target(roms_root, &f.path, &areas) else {
                continue;
            };
            let key = f.path.to_lowercase();
            if tokio::fs::metadata(&target).await.is_ok() {
                known.insert(key);
            } else if !known.contains(&key) {
                // Here once and gone since: deleted on purpose, not fetched again.
                want.push(f);
            }
        }
        if !want.is_empty() {
            let stopped = run.clone();
            download_rom_set(DownloadRomSetOptions {
                areas,
                signal: Some(run.ac.clone()),
                // Stopped for a delete: its half-fetched files go too (otherwise they stay, to resume from).
                remove_parts_on_cancel: Some(Arc::new(move || {
                    stopped.drop_parts.load(Ordering::SeqCst)
                })),
                ..DownloadRomSetOptions::new(
                    want.clone(),
                    roms_root,
                    downloads::fetcher(downloads::download_over(conn), host_game_id),
                )
            })
            .await?;
            known.extend(want.iter().map(|f| f.path.to_lowercase()));
            let bytes = total_size(&want);
            self.log.info(format!(
                "{title}: fetched {} missing update and DLC file(s) ({:.1} MB) from {}",
                want.len(),
                downloads::megabytes(bytes),
                h.name
            ));
            if !self.state().disposed {
                self.emit_updates(title, h, want.len(), bytes, None);
            }
        }
        if let Some(memory) = &mut self.state().updates_memory {
            let known = known.into_iter().collect();
            memory.known.insert(run.game_id.clone(), known);
        }
        Ok(UpdatesOutcome::Done)
    }

    /// Stops the catch-up fetch in progress (any, or only `game_id`'s) and waits for it to let go of its files (the
    /// answer; the stop itself is done when this returns). `for_delete`: the game is being deleted from this PC: its
    /// half-fetched files go too, it is not fetched for a while, and what the catch-up remembered of it is forgotten.
    pub(super) fn stop_updates_fetch(
        &self,
        game_id: Option<&str>,
        for_delete: bool,
    ) -> BoxFuture<'static, ()> {
        let now = self.now();
        let mut st = self.state();
        if let Some(id) = game_id.filter(|id| for_delete && !id.is_empty()) {
            st.updates_held.insert(id.to_string(), now);
            if let Some(memory) = &mut st.updates_memory {
                memory.known.shift_remove(id);
                let its = format!("{id}|");
                memory.checked.retain(|key, _| !key.starts_with(&its));
            }
        }
        let run = st
            .updates_fetch
            .as_ref()
            .filter(|run| game_id.map_or(true, |id| id.is_empty() || run.game_id == id));
        let Some(run) = run else {
            return futures::future::ready(()).boxed();
        };
        run.drop_parts.store(for_delete, Ordering::SeqCst);
        run.ac.cancel();
        match st.updates_run.clone() {
            Some(running) => running.boxed(),
            None => futures::future::ready(()).boxed(),
        }
    }

    /// An image that failed lately is not asked for on every refresh (the host lists it but cannot serve it).
    fn failed_lately(&self, key: &str) -> bool {
        let failed = self.state().failed_art.get(key).copied();
        failed.is_some_and(|at| self.now() - at < ART_RETRY_MS)
    }

    /// Fetch one host image into the cache (or take it from there); None (and remembered for a while) when it does not
    /// come, also when only an earlier revision's file is there (the host lists a new image it did not serve).
    async fn fetch_art(
        self: &Arc<Self>,
        host_id: &str,
        host_game_id: &str,
        kind: &str,
    ) -> Option<PathBuf> {
        let key = format!("{host_id}|{host_game_id}|{kind}");
        let rev = self
            .host_game_of(host_id, host_game_id)
            .and_then(|g| g.media_revs?.get(kind).cloned());
        let file = self
            .remote_media_file(host_id, host_game_id, kind, rev.as_deref())
            .await
            .filter(|file| is_media_revision(&file.to_string_lossy(), rev.as_deref()));
        let now = self.now();
        let mut st = self.state();
        if file.is_some() {
            st.failed_art.remove(&key);
        } else {
            st.failed_art.insert(key, now);
        }
        file
    }

    /// What a game of this PC lacks, filled from its copy on a host: metadata gaps and art kinds (from this PC's host
    /// cache, fetched when not there yet). None when there is nothing to copy (the pair is then done), else the copy
    /// (it starts when it is awaited); it resolves true when every image came.
    pub(super) fn host_copy_task(
        self: &Arc<Self>,
        mine: &Game,
        host_id: &str,
        host_game_id: &str,
    ) -> Option<BoxFuture<'static, anyhow::Result<bool>>> {
        let import_from_host = self.deps.import_from_host.clone()?;
        let theirs = self
            .host_game_of(host_id, host_game_id)
            .filter(|theirs| surely_same_game(mine, theirs))?;
        let metadata = metadata_gaps(&mine.metadata, &theirs.metadata);
        let kinds: Vec<String> = theirs
            .media_kinds
            .iter()
            .filter(|k| {
                lacks(mine, k) && !self.failed_lately(&format!("{host_id}|{host_game_id}|{k}"))
            })
            .cloned()
            .collect();
        if metadata.is_empty() && kinds.is_empty() {
            return None;
        }
        let inner = self.clone();
        let (id, host_id, host_game_id) = (
            mine.id.clone(),
            host_id.to_string(),
            host_game_id.to_string(),
        );
        Some(
            async move {
                let metadata: GameMetadata = serde_json::from_value(Value::Object(metadata))?;
                let mut missed = false;
                // The cover (and the details) land on their own first: the card shows its cover at once, not after
                // every other image has come from the host.
                let (first, rest): (Vec<String>, Vec<String>) =
                    kinds.into_iter().partition(|k| k == "cover");
                let more = !rest.is_empty();
                for (i, (kinds, metadata)) in [(first, metadata), (rest, GameMetadata::default())]
                    .into_iter()
                    .enumerate()
                {
                    if i > 0 && !more {
                        break;
                    }
                    let mut art = Vec::new();
                    for kind in kinds {
                        match inner.fetch_art(&host_id, &host_game_id, &kind).await {
                            Some(file) => art.push(host_art(&kind, file)),
                            None => missed = true,
                        }
                    }
                    import_from_host(&id, ImportFromHostUpdate { metadata, art }).await?;
                }
                Ok(!missed)
            }
            .boxed(),
        )
    }

    async fn run_sync(self: &Arc<Self>) {
        let mut tasks: Vec<SyncTask> = Vec::new();
        let remote = self.state().remote.clone();
        if self.deps.import_from_host.is_some() {
            for (game_id, infos) in &remote.also_on_host {
                if game_id.starts_with("remote:") {
                    continue;
                }
                let info = infos.iter().find(|i| self.is_online(&i.host_id));
                let (Some(info), Some(mine)) = (info, self.deps.library.get_game(game_id)) else {
                    continue;
                };
                let key = format!("{game_id}|{}|{}", info.host_id, info.host_game_id);
                if self.state().copied.contains(&key) {
                    continue;
                }
                let same = self
                    .host_game_of(&info.host_id, &info.host_game_id)
                    .is_some_and(|theirs| surely_same_game(&mine, &theirs));
                if !same {
                    continue;
                }
                let Some(copy) = self.host_copy_task(&mine, &info.host_id, &info.host_game_id)
                else {
                    self.state().copied.insert(key);
                    continue;
                };
                let inner = self.clone();
                tasks.push(SyncTask {
                    label: display_title(&mine),
                    run: async move {
                        // An image that did not come is asked for again on a later pass (after ART_RETRY_MS).
                        if copy.await? {
                            inner.state().copied.insert(key);
                        }
                        Ok(())
                    }
                    .boxed(),
                });
            }
        }

        // Host-only games' art, every game's cover before any other kind.
        const ORDER: [&str; 4] = ["cover", "logo", "hero", "icon"];
        let mut remote_art: [Vec<SyncTask>; ORDER.len() + 1] = Default::default();
        // Each host's image cache, listed once for the pass (not once per image).
        let mut cached_stems: HashMap<&str, HashSet<String>> = HashMap::new();
        for card in &remote.games {
            let Some(info) = card
                .remote
                .as_ref()
                .filter(|info| self.is_online(&info.host_id))
            else {
                continue;
            };
            let Some(theirs) = self.host_game_of(&info.host_id, &info.host_game_id) else {
                continue;
            };
            let host_id = info.host_id.as_str();
            if !cached_stems.contains_key(host_id) {
                let stems = names_in(&self.media_cache_dir(host_id))
                    .await
                    .iter()
                    .filter(|n| !n.ends_with(".tmp"))
                    .map(|n| without_extension(n).to_string())
                    .collect();
                cached_stems.insert(host_id, stems);
            }
            let stems = &cached_stems[host_id];
            for kind in &theirs.media_kinds {
                let rev = theirs
                    .media_revs
                    .as_ref()
                    .and_then(|revs| revs.get(kind))
                    .filter(|rev| !rev.is_empty())
                    .map(|rev| format!(".v{rev}"))
                    .unwrap_or_default();
                if stems.contains(&format!("{}-{kind}{rev}", sha1_hex(&info.host_game_id)))
                    || self.failed_lately(&format!("{host_id}|{}|{kind}", info.host_game_id))
                {
                    continue;
                }
                let slot = ORDER.iter().position(|k| k == kind).unwrap_or(ORDER.len());
                let (inner, host_id, host_game_id, kind) = (
                    self.clone(),
                    info.host_id.clone(),
                    info.host_game_id.clone(),
                    kind.clone(),
                );
                remote_art[slot].push(SyncTask {
                    label: card.title.clone(),
                    run: async move {
                        inner.fetch_art(&host_id, &host_game_id, &kind).await;
                        Ok(())
                    }
                    .boxed(),
                });
            }
        }
        tasks.extend(remote_art.into_iter().flatten());
        if tasks.is_empty() {
            return;
        }

        let total = tasks.len();
        self.log
            .info(format!("copying from the hosts: {total} item(s)"));
        let done = AtomicUsize::new(0);
        let last_report: Mutex<Option<Instant>> = Mutex::new(None);
        let report = |current: Option<String>, force: bool| {
            {
                let mut last = last_report.lock();
                let lately = last.is_some_and(|at| at.elapsed() < Duration::from_millis(400));
                if lately && !force {
                    return;
                }
                *last = Some(Instant::now());
            }
            if !self.state().disposed {
                self.emit_host_sync(done.load(Ordering::SeqCst), total, current);
            }
        };
        report(None, true);
        futures::stream::iter(tasks)
            .for_each_concurrent(HOST_SYNC_PARALLEL, |task| {
                let (report, done) = (&report, &done);
                async move {
                    if self.state().disposed {
                        return;
                    }
                    report(Some(task.label.clone()), false);
                    if let Err(err) = task.run.await {
                        self.log
                            .debug(format!("copying {}: {}", task.label, message(&err)));
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        report(None, true);
        self.log.info(format!(
            "copying from the hosts: {} of {total} done",
            done.load(Ordering::SeqCst)
        ));
    }

    // --- media proxy --------------------------------------------------------------------------------------------------

    pub(super) fn media_cache_dir(&self, host_id: &str) -> PathBuf {
        self.deps.data_dir.join("media-cache").join(host_id)
    }

    /// A host game's image in this PC's cache (fetched from the host the first time), or None. `rev`: the host's
    /// revision of the image (its offer's `media_revs`); the cached file is named by it (`<stem>.v<rev>.<ext>`), so an
    /// image the host replaced since (a game matched again: another cover) is fetched again and the old file goes. While
    /// the host cannot be reached the old file is still shown. Without a revision (an older host) the file first fetched
    /// is kept, as before.
    pub(super) async fn remote_media_file(
        self: &Arc<Self>,
        host_id: &str,
        host_game_id: &str,
        kind: &str,
        rev: Option<&str>,
    ) -> Option<PathBuf> {
        if !HOST_ID.is_match(host_id) || !MEDIA_KIND.is_match(kind) {
            return None;
        }
        let unusable = host_game_id.is_empty()
            || host_game_id.encode_utf16().count() > 512
            || host_game_id.chars().any(|c| c.is_ascii_control());
        if unusable {
            return None;
        }
        let kind_param: MediaKindParam = kind.parse().ok()?;
        let dir = self.media_cache_dir(host_id);
        let base = format!("{}-{kind}", sha1_hex(host_game_id));
        let stem = match rev.filter(|rev| MEDIA_REV.is_match(rev)) {
            Some(rev) => format!("{base}.v{rev}"),
            None => base.clone(),
        };
        if let Some(cached) = cached_media(&dir, &stem).await {
            return Some(cached);
        }
        let h = self.stored_host(host_id)?;
        let key = format!("{host_id}/{stem}");
        let job = {
            let mut st = self.state();
            match st.media_jobs.get(&key) {
                Some(running) => running.clone(),
                None => {
                    let inner = self.clone();
                    let (dir, base, stem, key_here) =
                        (dir.clone(), base.clone(), stem.clone(), key.clone());
                    let host_game_id = host_game_id.to_string();
                    let job = self.share_plain(async move {
                        // One that broke off is not kept: the next request fetches the image again.
                        let fetched = catch_panic_async(inner.fetch_media(
                            &h,
                            &host_game_id,
                            kind_param,
                            &dir,
                            &stem,
                        ))
                        .await
                        .unwrap_or_else(|_| Err(anyhow!("fetching the image broke off")));
                        let file = match fetched {
                            Ok(file) => file,
                            Err(err) => {
                                inner.log.debug(format!("media cache: {}", message(&err)));
                                None
                            }
                        };
                        // The host's current image is here: the files of its earlier revisions go.
                        if let Some(file) = file.as_ref().filter(|_| stem != base) {
                            drop_other_media(&dir, &base, file).await;
                        }
                        inner.state().media_jobs.remove(&key_here);
                        file
                    });
                    st.media_jobs.insert(key, job.clone());
                    job
                }
            }
        };
        match job.await {
            Some(file) => Some(file),
            None if stem == base => None,
            None => cached_media(&dir, &base).await,
        }
    }

    async fn fetch_media(
        &self,
        h: &StoredHost,
        host_game_id: &str,
        kind: MediaKindParam,
        dir: &Path,
        stem: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        let address = {
            let rt = self.runtime(&h.id);
            let rt = rt.lock();
            rt.preferred.clone().filter(|_| rt.online)
        };
        // Offline (or not refreshed yet): no request per image, the cards simply have no art.
        let Some(address) = address else {
            return Ok(None);
        };
        let media = match self.connect(h, &address).media(host_game_id, kind).await {
            Ok(media) => media,
            Err(err) => {
                self.log.debug(format!(
                    "media {kind} of {host_game_id} from {}: {}",
                    h.name,
                    message(&err)
                ));
                None
            }
        };
        let Some(media) = media else {
            return Ok(None);
        };
        let Some(ext) = image_ext(&media.type_) else {
            return Ok(None);
        };
        tokio::fs::create_dir_all(dir).await?;
        let file = dir.join(format!("{stem}.{ext}"));
        let tmp = dir.join(format!("{stem}.{ext}.{}.tmp", std::process::id()));
        tokio::fs::write(&tmp, &media.data).await?;
        rename_retry(&tmp, &file, RenameRetryOptions::default()).await?;
        Ok(Some(file))
    }

    // --- the remote library -------------------------------------------------------------------------------------------

    /// The remote library from the offers in hand (no request): an unreachable host shows its last offer.
    pub(super) fn rebuild(&self) {
        // One at a time, so an older answer never replaces a newer one. The same thread may come back here (a listener
        // of the event).
        let _turn = self.rebuild_turn.lock();
        let library = &self.deps.library;
        let mut offers: Vec<HostOfferInput> = Vec::new();
        for h in self.store().get().hosts {
            if self.is_my_client(&h.id) {
                continue;
            }
            let Some(rt) = self.state().runtimes.get(&h.id).cloned() else {
                continue;
            };
            let rt = rt.lock();
            if let Some(offer) = &rt.offer {
                offers.push(HostOfferInput {
                    host_id: h.id,
                    host_name: h.name,
                    games: offer.to_vec(),
                    offline: (!rt.online).then_some(true),
                    skew_ms: rt.skew_ms,
                });
            }
        }
        let own_games = library.games();
        let at = self.now();
        let mut remote =
            build_remote_library(&own_games, &offers, DateTime::from_timestamp_millis(at));
        let streaming = self.settings().streaming;
        for g in &mut remote.games {
            // When the hosts' games were last played shows on their host-only games only while this PC syncs play time.
            if !streaming.sync_playtime {
                g.last_played = None;
            }
            // The hosts' favourites show on their host-only games only while this PC syncs favourites.
            if !streaming.sync_favorites {
                g.favorite = false;
            }
        }
        if let Some(recomp_for) = &self.deps.recomp_for {
            // Which host-only games have a recompilation is this PC's to say (its catalogs, its installed
            // recompilations).
            for g in &mut remote.games {
                // This PC's match replaces the host's (its installed versions are the host's, not ours).
                if let Some(mine) = recomp_for(g) {
                    g.metadata.recomp = mine;
                }
            }
            // A recompilation-only card (its recompilation installed, the game not on this PC): the hosts' downloadable
            // copies of the same recompilation title, matched by this PC's catalogs (not by name or year), whether or
            // not they were folded into the card.
            let mut cards: HashMap<String, &str> = HashMap::new();
            for g in &own_games {
                let Some(key) = recomp_only_key(g) else {
                    continue;
                };
                // Its key when it was made, and the catalog's key for it now (a catalog change can move the title).
                cards.insert(key, &g.id);
                if let Some(current) = title_key(g.metadata.recomp.as_ref()) {
                    cards.insert(current, &g.id);
                }
            }
            if !cards.is_empty() {
                let mut sources: IndexMap<String, Vec<RemoteGameInfo>> = IndexMap::new();
                let stamp = iso(at);
                for offer in &offers {
                    for raw in &offer.games {
                        let Some(host_game) = sanitize_host_game(raw)
                            .filter(|g| g.source == SourceId::Rom && g.no_rom_file != Some(true))
                        else {
                            continue;
                        };
                        let game = host_game_as_game(offer, &host_game, &stamp);
                        let Some(info) = game.remote.clone().filter(|r| r.downloadable) else {
                            continue;
                        };
                        let key = title_key(recomp_for(&game).flatten().as_ref());
                        if let Some(card) = key.and_then(|key| cards.get(&key)) {
                            sources.entry(card.to_string()).or_default().push(info);
                        }
                    }
                }
                if !sources.is_empty() {
                    remote.recomp_sources = Some(sources);
                }
            }
        }
        // A host's ROM this PC's RetroAchievements account read: its own counts (or "none") replace the host's.
        if let Some(remote_retro) = &self.deps.remote_retro {
            replace_games(&mut remote, |g| {
                let answer = remote_retro(&g.id);
                with_remote_retro(g, answer)
            });
        }
        // A host's Steam game this PC asked Steam about (its page opened) when the host had no Workshop answer for it.
        if let Some(remote_workshop) = &self.deps.remote_workshop {
            replace_games(&mut remote, |g| {
                let answer = remote_workshop(&g.id);
                with_remote_workshop(g, answer)
            });
        }
        let base: HashMap<String, Game> = remote
            .games
            .iter()
            .map(|g| (g.id.clone(), g.clone()))
            .collect();
        // This PC's cloud and the user's own edits of host-only games (LibraryService::view_remote).
        replace_games(&mut remote, |g| library.view_remote(g));
        let remote = Arc::new(remote);
        let disposed = {
            let mut st = self.state();
            st.remote_base = base;
            st.remote = remote.clone();
            st.disposed
        };
        let systems: IndexSet<String> = remote
            .games
            .iter()
            .filter(|g| g.source == SourceId::Rom)
            .map(|g| g.platform_id.clone())
            .collect();
        if let Some(register) = &self.deps.register_system_platforms {
            if !systems.is_empty() {
                register(systems.into_iter().collect());
            }
        }
        // The screens get the games without the game page's long fields (shared library_game.rs; api.get_game_details
        // has them); `remote` itself stays whole for main (remote_library, the achievements, the downloads).
        if !disposed {
            self.deps
                .events
                .emit(PlayOutEvent::StreamingLibrary(screen_remote_library(
                    &remote,
                )));
        }
    }
}

fn replace_games(remote: &mut RemoteLibrary, with: impl Fn(Game) -> Game) {
    remote.games = std::mem::take(&mut remote.games)
        .into_iter()
        .map(with)
        .collect();
}

/// The recompilation title a game was matched with.
pub(super) fn title_key(recomp: Option<&GameRecompInfo>) -> Option<String> {
    recomp
        .map(|r| r.title_key.clone())
        .filter(|key| !key.is_empty())
}
