//! ROM downloads from the hosts, one at a time in the install queue's turn.

use super::host::{is_texture_entry, is_updates_entry};
use super::library::{listed_files, title_key, total_size};
use super::*;

/// How far a download got.
#[derive(Clone, Copy)]
pub(super) struct Step {
    bytes_done: i64,
    bytes_total: i64,
    percent: f64,
}

type Settled = Shared<BoxFuture<'static, Option<InstallQueueOutcome>>>;

pub(super) struct DownloadJob {
    game_id: String,
    host_id: String,
    host_game_id: String,
    /// The game's path relative to the host's ROM root: the downloaded game has the same one here.
    external_id: String,
    title: String,
    pub ac: CancellationToken,
    /// Stopped because the user paused it (the queue's stop(Pause)): its .part files stay, it ends as 'paused'.
    paused: AtomicBool,
    /// The last progress it reported, so a paused job keeps showing how far it got.
    last_step: Mutex<Option<Step>>,
    /// Settles when run_download of this job ended: `Retry` when the host could not be reached (the queue keeps it).
    settled: Mutex<Option<Settled>>,
}

/// A host game that can be downloaded now into the ROM folder.
pub(super) struct DownloadTarget {
    pub h: StoredHost,
    pub game: Game,
    host_game_id: String,
    roms_root: PathBuf,
}

/// A queued download that waits for its host's files.
pub(super) struct AwaitedFiles {
    pub host_id: String,
    whose: NotReady,
}

impl AwaitedFiles {
    /// Whether the download of `game_id` from `host_id` waits for what this one (of `own_id`) waits for.
    fn holds(&self, own_id: &str, game_id: &str, host_id: &str) -> bool {
        own_id == game_id || (self.whose == NotReady::Host && self.host_id == host_id)
    }
}

/// What an event of a download adds to its progress.
#[derive(Default)]
struct DownloadNote {
    message: Option<String>,
    installed_game_id: Option<String>,
    host_offline: Option<bool>,
}

/// Fetches one file of a host's game (game id, path, destination, options).
pub(super) type DownloadFile = Arc<
    dyn Fn(String, String, PathBuf, DownloadOptions) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

pub(super) fn download_over(conn: Arc<dyn HostConnection>) -> DownloadFile {
    Arc::new(move |game_id, path, dest, options| {
        let conn = conn.clone();
        async move { conn.download_file(&game_id, &path, &dest, options).await }.boxed()
    })
}

fn download_in(session: Arc<dyn DownloadSession>) -> DownloadFile {
    Arc::new(move |game_id, path, dest, options| {
        let session = session.clone();
        async move { session.download_file(&game_id, &path, &dest, options).await }.boxed()
    })
}

fn too_much_data() -> anyhow::Error {
    anyhow!(tr!("mainStreaming.download.tooMuchData"))
}

/// rom_transfer's fetcher over the host connection, with its contract enforced here: stop and fail once the host sends
/// past the listed size, refuse a whole-file answer to a resumed request, report bytes as they arrive.
pub(super) fn fetcher(download: DownloadFile, host_game_id: &str) -> FetchRomFile {
    let host_game_id = host_game_id.to_string();
    Arc::new(move |req: RomFetchRequest| {
        fetch_file(download.clone(), host_game_id.clone(), req).boxed()
    })
}

async fn fetch_file(
    download: DownloadFile,
    host_game_id: String,
    req: RomFetchRequest,
) -> anyhow::Result<()> {
    if req.signal.as_ref().is_some_and(|s| s.is_cancelled()) {
        return Err(Cancelled.into());
    }
    // Ends with the request's own signal, and alone when the host sends too much.
    let signal = req
        .signal
        .as_ref()
        .map_or_else(CancellationToken::new, |s| s.child_token());
    let written = Arc::new(AtomicI64::new(0));
    let overflow = Arc::new(AtomicBool::new(false));
    let mut attempt: u32 = 1;
    let fetched = loop {
        let on_bytes = {
            let (written, overflow, signal) = (written.clone(), overflow.clone(), signal.clone());
            let (report, from, size) = (req.on_bytes.clone(), req.from, req.size);
            move |n: u64| {
                let n = i64::try_from(n).unwrap_or(i64::MAX);
                let so_far = written.fetch_add(n, Ordering::SeqCst).saturating_add(n);
                report(n);
                if from.saturating_add(so_far) > size && !overflow.swap(true, Ordering::SeqCst) {
                    signal.cancel();
                }
            }
        };
        // A retry resumes from what the .part holds by now.
        let from = req.from + written.load(Ordering::SeqCst);
        let answer = download(
            host_game_id.clone(),
            req.path.clone(),
            req.dest.clone(),
            DownloadOptions {
                from: Some(from.max(0) as u64),
                strict_range: Some(true),
                signal: Some(signal.clone()),
                on_bytes: Some(Arc::new(on_bytes)),
            },
        )
        .await;
        let Err(err) = answer else {
            break Ok(());
        };
        // 429: the host's per-client streams are all in use (Emulation sync shares them). Wait a moment, try again.
        let busy = err
            .downcast_ref::<HostRequestError>()
            .is_some_and(|e| e.status == 429);
        if !busy || signal.is_cancelled() || attempt >= BUSY_RETRIES {
            break Err(err);
        }
        tokio::select! {
            biased;
            () = signal.cancelled() => break Err(Cancelled.into()),
            () = sleep_ms(BUSY_RETRY_MS * u64::from(attempt)) => {}
        }
        attempt += 1;
    };
    if overflow.load(Ordering::SeqCst) {
        return Err(too_much_data());
    }
    fetched
}

pub(super) fn megabytes(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

impl Inner {
    fn emit_download(
        &self,
        job: &DownloadJob,
        state: RomDownloadProgressState,
        step: Option<Step>,
        note: DownloadNote,
    ) {
        if self.state().disposed {
            return;
        }
        let done = state == RomDownloadProgressState::Done;
        let step = step.unwrap_or(Step {
            bytes_done: 0,
            bytes_total: 0,
            percent: if done { 100.0 } else { 0.0 },
        });
        self.deps
            .events
            .emit(PlayOutEvent::StreamingDownload(RomDownloadProgress {
                game_id: job.game_id.clone(),
                host_id: job.host_id.clone(),
                state,
                bytes_done: step.bytes_done,
                bytes_total: step.bytes_total,
                percent: step.percent,
                message: note.message,
                host_offline: note.host_offline,
                installed_game_id: note.installed_game_id,
            }));
    }

    /// Only the game's current job speaks for it: a stopped older one ending late must not cancel or clear a new one.
    fn is_live(&self, job: &Arc<DownloadJob>) -> bool {
        let st = self.state();
        let current = st.downloads.get(&job.game_id);
        current.is_some_and(|current| Arc::ptr_eq(current, job))
    }

    fn report_download(
        &self,
        job: &Arc<DownloadJob>,
        state: RomDownloadProgressState,
        step: Option<Step>,
        note: DownloadNote,
    ) {
        if self.is_live(job) {
            self.emit_download(job, state, step, note);
        }
    }

    /// The host answered: downloads from it held back while it was unreachable may go again.
    pub(super) fn host_seen(&self, h: &StoredHost) {
        {
            let mut st = self.state();
            if !st.unreachable_hosts.remove(&h.id) || st.disposed {
                return;
            }
        }
        self.log.info(format!(
            "{} answers again; its queued downloads may continue",
            h.name
        ));
        self.deps.install_queue.poke();
    }

    /// One download at a time: the install queue starts it in its turn (HostRomRunner below). Resolves `Retry` when the
    /// host could not be reached: the queue keeps the entry waiting at its place, and the host's downloads wait for it.
    async fn run_download(
        self: &Arc<Self>,
        job: &Arc<DownloadJob>,
        h: &StoredHost,
        roms_root: &Path,
    ) -> Option<InstallQueueOutcome> {
        let run = async {
            let first_path = self.transfer(job, h, roms_root).await?;
            self.add_downloaded(job, h, &first_path).await
        };
        let ended = catch_panic_async(run)
            .await
            .unwrap_or_else(|_| Err(anyhow!("the download broke off")));
        let outcome = match ended {
            // Past the transfer: a pause pressed meanwhile came too late, the download is over either way.
            Ok(()) => Some(InstallQueueOutcome::Finished),
            Err(err) => self.download_failed(job, h, &err),
        };
        let mut st = self.state();
        st.jobs.retain(|other| !Arc::ptr_eq(other, job));
        let current = st.downloads.get(&job.game_id);
        if current.is_some_and(|current| Arc::ptr_eq(current, job)) {
            st.downloads.remove(&job.game_id);
        }
        outcome
    }

    fn download_failed(
        self: &Arc<Self>,
        job: &Arc<DownloadJob>,
        h: &StoredHost,
        err: &anyhow::Error,
    ) -> Option<InstallQueueOutcome> {
        let title = &job.title;
        if job.ac.is_cancelled() && job.paused.load(Ordering::SeqCst) {
            // Paused: what it has stays in the .part files, and the next start continues from there.
            let step = *job.last_step.lock();
            self.report_download(
                job,
                RomDownloadProgressState::Paused,
                step,
                DownloadNote::default(),
            );
            self.log.info(format!("download of {title} paused"));
        } else if job.ac.is_cancelled() {
            self.report_download(
                job,
                RomDownloadProgressState::Cancelled,
                None,
                DownloadNote::default(),
            );
            self.log.info(format!("download of {title} cancelled"));
        } else if err.downcast_ref::<HostUnreachableError>().is_some() && !self.state().disposed {
            self.log.warn(format!(
                "download of {title} waits: {} cannot be reached ({})",
                h.name,
                message(err)
            ));
            // Said once per outage: the host's other downloads are not started until it answers again.
            if self.state().unreachable_hosts.insert(h.id.clone()) {
                self.report_download(
                    job,
                    RomDownloadProgressState::Failed,
                    None,
                    DownloadNote {
                        message: Some(host_offline_message(&h.name)),
                        host_offline: Some(true),
                        ..Default::default()
                    },
                );
            }
            return Some(InstallQueueOutcome::Retry);
        } else if let Some(whose) = not_ready_of(err).filter(|_| !self.state().disposed) {
            // The host is not available after all. Nothing is said to the user, only to the log: the game keeps its
            // place in the install queue and goes on by itself.
            self.log.warn(format!(
                "download of {title} waits: {} cannot send its files yet ({})",
                h.name,
                message(err)
            ));
            self.state().awaited_files.insert(
                job.game_id.clone(),
                AwaitedFiles {
                    host_id: h.id.clone(),
                    whose,
                },
            );
            self.report_download(
                job,
                RomDownloadProgressState::Cancelled,
                None,
                DownloadNote::default(),
            );
            self.watch_files(job, h);
            return Some(InstallQueueOutcome::Retry);
        } else {
            self.log.warn(format!(
                "download of {title} from {} failed: {}",
                h.name,
                message(err)
            ));
            let text = tr!("mainStreaming.download.failed", "error" => message(err));
            self.report_download(
                job,
                RomDownloadProgressState::Failed,
                None,
                DownloadNote {
                    message: Some(text),
                    ..Default::default()
                },
            );
        }
        None
    }

    /// Asks the host for the files of a download that waits for them (awaited_files) until it lists them, then the queue
    /// starts the download again. Asked from here and not by starting it each time, so the queue's other entries go on.
    fn watch_files(self: &Arc<Self>, job: &DownloadJob, h: &StoredHost) {
        let weak = Arc::downgrade(self);
        let sleep = self.io.sleep.clone();
        let (h, title) = (h.clone(), job.title.clone());
        let (game_id, host_game_id) = (job.game_id.clone(), job.host_game_id.clone());
        self.spawn(async move {
            let mut asked = 0;
            loop {
                sleep(if asked < HOST_FILES_QUICK_TRIES {
                    HOST_FILES_RETRY_MS
                } else {
                    HOST_FILES_SLOW_MS
                })
                .await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.state().disposed {
                    return;
                }
                if inner.asleep() {
                    continue;
                }
                asked += 1;
                let queue = &inner.deps.install_queue;
                // Neither when it was taken out of the queue, nor when the host stopped offering it (its start says so).
                let wanted = queue.list().iter().any(|e| e.game_id == game_id)
                    && inner.host_offer_game(&h.id, &host_game_id).is_some();
                let whose = if wanted {
                    let listed = async {
                        let (conn, _) = inner.reach(&h).await?;
                        conn.rom_files(&host_game_id).await.map_err(listing_error)
                    }
                    .await;
                    if listed.is_ok() {
                        inner.log.info(format!(
                            "{} can send the files of {title} now; its download may continue",
                            h.name
                        ));
                    }
                    listed.err().as_ref().and_then(not_ready_of)
                } else {
                    None
                };
                let changed = {
                    let mut st = inner.state();
                    let Some(awaited) = st.awaited_files.get_mut(&game_id) else {
                        return;
                    };
                    match whose {
                        Some(whose) => std::mem::replace(&mut awaited.whose, whose) != whose,
                        // Its files are there, or something else is wrong now: the download itself finds out.
                        None => st.awaited_files.remove(&game_id).is_some(),
                    }
                };
                if changed {
                    queue.poke();
                }
                if whose.is_none() {
                    return;
                }
            }
        });
    }

    /// The game's files, fetched into the ROM folder; the path of its first one on the wire.
    ///
    /// reach() failing means the host does not answer (held in download_failed). A network error after it answered (a
    /// dropped connection mid-transfer) is retried up to HOST_TRANSFER_ATTEMPTS in all, then fails like any other error:
    /// the host is up, so its other downloads are not held for it.
    async fn transfer(
        self: &Arc<Self>,
        job: &Arc<DownloadJob>,
        h: &StoredHost,
        roms_root: &Path,
    ) -> anyhow::Result<String> {
        let mut attempt = 1;
        loop {
            let (conn, _) = self.reach(h).await?;
            // The files go over a few kept-alive connections (each pin-checked when it opens) rather than one handshake
            // per file: a texture pack can be thousands of small files.
            let session = conn.download_session();
            let result = self
                .transfer_once(job, h, roms_root, &conn, session.clone(), attempt)
                .await;
            let result = match result {
                Err(err) => {
                    let again = !job.ac.is_cancelled()
                        && !self.state().disposed
                        && attempt < HOST_TRANSFER_ATTEMPTS
                        && is_host_unreachable(&err);
                    if again {
                        self.log.warn(format!(
                            "download of {} from {} broke off ({}); trying again ({}/{HOST_TRANSFER_ATTEMPTS})",
                            job.title,
                            h.name,
                            message(&err),
                            attempt + 1
                        ));
                        (self.io.sleep)(HOST_TRANSFER_RETRY_MS).await;
                    }
                    if again && !job.ac.is_cancelled() {
                        None
                    } else {
                        Some(Err(err))
                    }
                }
                Ok(first_path) => Some(Ok(first_path)),
            };
            if let Some(session) = session {
                session.close();
            }
            if let Some(result) = result {
                return result;
            }
            attempt += 1;
        }
    }

    async fn transfer_once(
        self: &Arc<Self>,
        job: &Arc<DownloadJob>,
        h: &StoredHost,
        roms_root: &Path,
        conn: &Arc<dyn HostConnection>,
        session: Option<Arc<dyn DownloadSession>>,
        attempt: u32,
    ) -> anyhow::Result<String> {
        let files = listed_files(
            conn.rom_files(&job.host_game_id)
                .await
                .map_err(listing_error)?,
        );
        let Some(first_path) = files.first().map(|f| f.path.clone()) else {
            return Err(anyhow!(
                tr!("mainStreaming.download.noFiles", "name" => &h.name)
            ));
        };
        let title = &job.title;
        if attempt == 1 {
            let textures: Vec<&RomFile> =
                files.iter().filter(|f| is_texture_entry(&f.path)).collect();
            if !textures.is_empty() {
                self.log.info(format!(
                    "{title}: {} texture pack file(s) ({:.1} MB) come along to texturepacks",
                    textures.len(),
                    megabytes(total_size(textures.iter().copied()))
                ));
            }
            let updates: Vec<&RomFile> =
                files.iter().filter(|f| is_updates_entry(&f.path)).collect();
            if !updates.is_empty() {
                self.log.info(format!(
                    "{title}: {} update and DLC file(s) ({:.1} MB) come along to Updates and DLC",
                    updates.len(),
                    megabytes(total_size(updates.iter().copied()))
                ));
            }
        }
        let fetch_host = fetcher(
            match session {
                Some(session) => download_in(session),
                None => download_over(conn.clone()),
            },
            &job.host_game_id,
        );
        // The progress events are spaced out; counting the bytes as they arrive too keeps `last_step` exact for the
        // 'paused' event (the next progress event replaces it with the same count).
        let fetch: FetchRomFile = {
            let job = job.clone();
            Arc::new(move |req: RomFetchRequest| {
                let (job, report) = (job.clone(), req.on_bytes.clone());
                fetch_host(RomFetchRequest {
                    on_bytes: Arc::new(move |n: i64| {
                        if let Some(last) = job.last_step.lock().as_mut().filter(|_| n > 0) {
                            last.bytes_done =
                                last.bytes_done.saturating_add(n).min(last.bytes_total);
                            last.percent = if last.bytes_total > 0 {
                                (last.bytes_done as f64 / last.bytes_total as f64 * 100.0).floor()
                            } else {
                                100.0
                            };
                        }
                        report(n);
                    }),
                    ..req
                })
            })
        };
        let on_progress = {
            let (inner, job) = (Arc::downgrade(self), job.clone());
            move |step: RomDownloadStep| {
                let step = Step {
                    bytes_done: step.bytes_done,
                    bytes_total: step.bytes_total,
                    percent: step.percent,
                };
                *job.last_step.lock() = Some(step);
                if let Some(inner) = inner.upgrade() {
                    inner.report_download(
                        &job,
                        RomDownloadProgressState::Downloading,
                        Some(step),
                        DownloadNote::default(),
                    );
                }
            }
        };
        let on_skipped = {
            let (log, title) = (self.log.clone(), title.clone());
            move |path: &str, reason: &str| {
                log.warn(format!("{title}: {path} skipped (fetched later): {reason}"));
            }
        };
        // download_rom_set writes the game's sheets (.cue, .m3u, ...) last, so no scan meanwhile imports half a game.
        download_rom_set(DownloadRomSetOptions {
            // A PS3 game's updates and DLC go to this PC's PS3 HDD, its texture packs to this PC's texturepacks.
            areas: self.rom_areas().await,
            signal: Some(job.ac.clone()),
            on_skipped: Some(Arc::new(on_skipped)),
            on_progress: Some(Arc::new(on_progress)),
            ..DownloadRomSetOptions::new(files, roms_root, fetch)
        })
        .await?;
        Ok(first_path)
    }

    /// The downloaded files are here: they become a game of this PC, with what it had as the host's game.
    async fn add_downloaded(
        self: &Arc<Self>,
        job: &Arc<DownloadJob>,
        h: &StoredHost,
        first_path: &str,
    ) -> anyhow::Result<()> {
        let library = &self.deps.library;
        self.log.info(format!(
            "downloaded {} from {}; scanning ROMs",
            job.title, h.name
        ));
        let keys: Vec<String> = [job.external_id.as_str(), first_path]
            .iter()
            .filter(|k| !k.is_empty())
            .map(|k| k.to_lowercase())
            .collect();
        let find = || {
            library
                .games()
                .into_iter()
                .find(|g| g.source == SourceId::Rom && keys.contains(&g.external_id.to_lowercase()))
        };
        self.deps.scan.run(Some(vec![SourceId::Rom])).await?;
        let mut local = find();
        if local.is_none() {
            // run() joins a ROM scan already in flight, which may have walked the folder before these files were there;
            // that one is finished now, so this is a fresh scan.
            self.deps.scan.run(Some(vec![SourceId::Rom])).await?;
            local = find();
        }
        // An installed PS3 game gets no card of its own where a game of the ROM folder (a .ps3 file) starts it.
        if local.is_none() {
            if let Some(root) = self.emulation_root() {
                let hdd = active_ps3_hdd_dir(&root).await;
                local = game_standing_for(&job.external_id, &hdd, &library.games()).await;
            }
        }
        let Some(local) = local else {
            let text = tr!("mainStreaming.download.notScanned", "title" => &job.title);
            self.report_download(
                job,
                RomDownloadProgressState::Failed,
                None,
                DownloadNote {
                    message: Some(text),
                    ..Default::default()
                },
            );
            return Ok(());
        };
        // The user's edit of the host's copy goes with it (fields this PC's record has no edit of).
        library.adopt_remote_metadata_edit(&local.id, Some(&job.host_game_id));
        // The downloaded game keeps the art and details it had as the host's game (already in this PC's host cache):
        // copied now, not on the next pass after a refresh, so its card never goes blank meanwhile.
        if let Some(copy) = self.host_copy_task(&local, &job.host_id, &job.host_game_id) {
            match copy.await {
                Ok(true) => {
                    let key = format!("{}|{}|{}", local.id, job.host_id, job.host_game_id);
                    self.state().copied.insert(key);
                }
                Ok(false) => {}
                Err(err) => self.log.warn(format!(
                    "art of {} from {}: {}",
                    job.title,
                    h.name,
                    message(&err)
                )),
            }
        }
        if let Err(err) = self.take_host_title(job, &local) {
            self.log.warn(format!(
                "title of {} from {}: {}",
                job.title,
                h.name,
                message(&err)
            ));
        }
        self.report_download(
            job,
            RomDownloadProgressState::Done,
            None,
            DownloadNote {
                installed_game_id: Some(local.id),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// The original of a recompilation-only game: when its file name does not say what it is, it takes the host's
    /// title, so this PC's recompilation match finds it (and the recompilation's card merges into it).
    fn take_host_title(&self, job: &DownloadJob, local: &Game) -> anyhow::Result<()> {
        let library = &self.deps.library;
        let Some(recomp_for) = &self.deps.recomp_for else {
            return Ok(());
        };
        let Some(source) = self.host_offer_game(&job.host_id, &job.host_game_id) else {
            return Ok(());
        };
        let Some(key) = title_key(recomp_for(&source).flatten().as_ref()) else {
            return Ok(());
        };
        let for_card = library.games().iter().any(|g| {
            recomp_only_key(g).is_some_and(|own| {
                own == key || title_key(g.metadata.recomp.as_ref()).as_ref() == Some(&key)
            })
        });
        if !for_card || local.title == source.title || recomp_for(local).flatten().is_some() {
            return Ok(());
        }
        library.apply_metadata(
            &local.id,
            ApplyMetadataUpdate {
                title: Some(source.title),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                ..Default::default()
            },
        )
    }

    /// A host's game as its last offer has it (any game of that host, folded into a local card or not).
    fn host_offer_game(&self, host_id: &str, host_game_id: &str) -> Option<Game> {
        let h = self.stored_host(host_id)?;
        let offer = self.offer_of(host_id)?;
        let host_game = offer
            .iter()
            .filter_map(|raw| sanitize_host_game(raw))
            .find(|g| g.id == host_game_id)?;
        let from = HostOfferInput {
            host_id: host_id.to_string(),
            host_name: h.name,
            // Only what the game says of itself is asked for, not the rest of the offer.
            games: Vec::new(),
            offline: (!self.is_online(host_id)).then_some(true),
            skew_ms: None,
        };
        Some(host_game_as_game(&from, &host_game, &iso(self.now())))
    }

    /// A host game that can be downloaded now into the ROM folder, or why not. The checks run when the user asks (the
    /// error is given to them) and again at the entry's turn in the queue (the host may have gone meanwhile).
    pub(super) fn download_target(&self, game_id: &str) -> Result<DownloadTarget, String> {
        let parsed = parse_remote_game_id(game_id)
            .ok_or_else(|| tr!("mainStreaming.download.onlyHostGames"))?;
        let roms_root = self
            .roms_root()
            .ok_or_else(|| tr!("mainStreaming.download.chooseEmulationFolder"))?;
        let h = self
            .stored_host(&parsed.host_id)
            .ok_or_else(|| tr!("mainStreaming.stream.notPaired"))?;
        // A host-only game, else the host's game as its own list has it (a recompilation-only card's original that was
        // folded into the card; also before this PC's recompilation catalog is loaded, as after a restart).
        let remote = self.state().remote.clone();
        let game = remote
            .games
            .iter()
            .find(|g| g.id == game_id)
            .cloned()
            .or_else(|| self.host_offer_game(&parsed.host_id, &parsed.host_game_id))
            .ok_or_else(|| tr!("mainStreaming.download.notOffered", "name" => &h.name))?;
        let host_game_id = game
            .remote
            .as_ref()
            .filter(|r| r.downloadable)
            .map(|r| r.host_game_id.clone())
            .ok_or_else(|| tr!("mainStreaming.download.notDownloadable"))?;
        Ok(DownloadTarget {
            h,
            game,
            host_game_id,
            roms_root,
        })
    }

    /// The queued downloads from this host (its games are gone once it is removed).
    pub(super) fn queued_from(&self, host_id: &str) -> Vec<InstallQueueEntry> {
        let from = |e: &InstallQueueEntry| {
            e.kind == InstallQueueEntryKind::HostRom
                && host_of(&e.game_id).is_some_and(|id| id == host_id)
        };
        let mut entries = self.deps.install_queue.list();
        entries.retain(from);
        entries
    }

    async fn start_download(
        self: &Arc<Self>,
        entry: InstallQueueEntry,
        options: InstallQueueStartOptions,
    ) -> InstallQueueStart {
        let failed = |error: String| InstallQueueStart {
            error: Some(error),
            ..Default::default()
        };
        let InstallQueueStartOptions {
            resumed, signal, ..
        } = options;
        self.ready().await;
        // The hosts' games are known once their saved lists were read (start); a game queued before that (its turn came
        // at once at start-up) would otherwise be "not offered".
        within(self.offers_loaded.cancelled(), OFFERS_WAIT_MS).await;
        // After a restart the hosts' games are only known once they answered (or their saved lists were read).
        if resumed {
            tokio::select! {
                () = self.first_refresh.cancelled() => {}
                () = (self.io.sleep)(RESUME_WAIT_MS) => {}
            }
        }
        let closing = || tr!("mainStreaming.download.closing");
        if self.state().disposed {
            return failed(closing());
        }
        if signal.is_cancelled() {
            return InstallQueueStart::default();
        }
        let target = match self.download_target(&entry.game_id) {
            Ok(target) => target,
            Err(error) => return failed(error),
        };
        // A stopped older download of this game ends first, so two never write the same files.
        let older = self.state().downloads.get(&entry.game_id).cloned();
        if let Some(older) = older {
            older.ac.cancel();
            let settled = older.settled.lock().clone();
            if let Some(settled) = settled {
                let wait = self
                    .deps
                    .older_download_wait_ms
                    .unwrap_or(OLDER_JOB_WAIT_MS);
                within(settled, wait).await;
            }
            if self.state().disposed {
                return failed(closing());
            }
            if signal.is_cancelled() {
                return InstallQueueStart::default();
            }
        }
        let job = Arc::new(DownloadJob {
            game_id: entry.game_id.clone(),
            host_id: target.h.id.clone(),
            host_game_id: target.host_game_id,
            external_id: target.game.external_id.clone(),
            title: display_title(&target.game),
            ac: CancellationToken::new(),
            paused: AtomicBool::new(false),
            last_step: Mutex::new(None),
            settled: Mutex::new(None),
        });
        {
            let mut st = self.state();
            st.downloads.insert(job.game_id.clone(), job.clone());
            st.jobs.push(job.clone());
        }
        // A catch-up fetch of missing updates gives way (its .part files stay; it resumes at a later refresh).
        drop(self.stop_updates_fetch(None, false));
        self.emit_download(
            &job,
            RomDownloadProgressState::Downloading,
            None,
            DownloadNote::default(),
        );
        let settled: Settled = {
            let (inner, job) = (self.clone(), job.clone());
            let (h, roms_root) = (target.h, target.roms_root);
            self.share_plain(async move { inner.run_download(&job, &h, &roms_root).await })
        };
        *job.settled.lock() = Some(settled.clone());
        // Stops this job only, never a newer download of the same game. Paused or cancelled alike, the .part files stay
        // (download_rom_set keeps them), so a resumed or re-added download continues from them.
        InstallQueueStart {
            error: None,
            done: Some(settled.boxed()),
            stop: Some(Arc::new(move |reason| {
                if job.ac.is_cancelled() {
                    return;
                }
                if reason == Some(InstallQueueStopReason::Pause) {
                    job.paused.store(true, Ordering::SeqCst);
                }
                job.ac.cancel();
            })),
        }
    }
}

/// The host a `remote:` game is of.
fn host_of(game_id: &str) -> Option<String> {
    parse_remote_game_id(game_id).map(|parsed| parsed.host_id)
}

/// What the install queue starts a host's ROM with.
pub(super) struct HostRomRunner(pub Weak<Inner>);

#[async_trait]
impl InstallQueueRunner for HostRomRunner {
    async fn start(
        &self,
        entry: InstallQueueEntry,
        options: InstallQueueStartOptions,
    ) -> anyhow::Result<InstallQueueStart> {
        match self.0.upgrade() {
            Some(inner) => Ok(inner.start_download(entry, options).await),
            None => Err(anyhow!(tr!("mainStreaming.download.closing"))),
        }
    }

    fn ready(&self, entry: &InstallQueueEntry) -> bool {
        let (Some(inner), Some(host_id)) = (self.0.upgrade(), host_of(&entry.game_id)) else {
            return true;
        };
        let st = inner.state();
        !st.unreachable_hosts.contains(&host_id)
            && !st
                .awaited_files
                .iter()
                .any(|(id, awaited)| awaited.holds(id, &entry.game_id, &host_id))
    }

    fn waiting_for(&self, entry: &InstallQueueEntry) -> Option<String> {
        let (inner, host_id) = (self.0.upgrade()?, host_of(&entry.game_id)?);
        if !inner.state().unreachable_hosts.contains(&host_id) {
            return None;
        }
        let name = inner
            .stored_host(&host_id)
            .map_or_else(|| entry.from.clone(), |h| h.name);
        Some(host_offline_message(&name))
    }

    fn report_error(&self, entry: &InstallQueueEntry, text: &str) {
        let Some(inner) = self.0.upgrade() else {
            return;
        };
        if inner.state().disposed {
            return;
        }
        inner
            .deps
            .events
            .emit(PlayOutEvent::StreamingDownload(RomDownloadProgress {
                game_id: entry.game_id.clone(),
                host_id: host_of(&entry.game_id).unwrap_or_default(),
                state: RomDownloadProgressState::Failed,
                bytes_done: 0,
                bytes_total: 0,
                percent: 0.0,
                message: Some(text.to_string()),
                host_offline: None,
                installed_game_id: None,
            }));
    }
}
