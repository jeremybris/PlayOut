//! What the host service answers its paired clients (host_server.rs [`HostHandlers`]).

use super::host::without_areas;
use super::*;

/// The service behind the host service's requests. Weak: the running host service belongs to it.
pub(super) struct Handlers(pub Weak<Inner>);

/// "1 game", "2 games".
pub(super) fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The other PC's clock (ms) from its message, or `fallback` when it sent none.
pub(super) fn their_clock(now: Option<&Value>, fallback: f64) -> f64 {
    now.and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(fallback)
}

/// An empty JSON object's place for what the caller left out.
static NOTHING: Value = Value::Null;

fn part<'a>(body: &'a Value, name: &str) -> &'a Value {
    body.get(name).unwrap_or(&NOTHING)
}

fn json_list<T: Serialize>(items: &[T]) -> anyhow::Result<Vec<Value>> {
    items
        .iter()
        .map(|item| serde_json::to_value(item).map_err(anyhow::Error::from))
        .collect()
}

/// A set as the host service sends it.
fn file_list(set: &RomFileSet) -> RomFileList {
    RomFileList {
        files: set
            .files
            .iter()
            .map(|f| WireRomFile {
                path: f.path.clone(),
                size: f.size.max(0) as u64,
                mtime_ms: f.mtime_ms.map(|t| t as f64),
            })
            .collect(),
        total_bytes: set.total_bytes.max(0) as u64,
    }
}

impl Handlers {
    fn inner(&self) -> anyhow::Result<Arc<Inner>> {
        self.0
            .upgrade()
            .ok_or_else(|| anyhow!("PlayOut is closing"))
    }
}

impl Inner {
    /// The offered ROM game whose files `ctx` may have, and this PC's ROM folder.
    fn sendable_rom(&self, ctx: &RequestContext, game_id: &str) -> Option<(Game, PathBuf)> {
        if self.is_my_host(ctx) {
            return None;
        }
        let game = self.offered_game(game_id)?;
        let roms_root = self.roms_root()?;
        // A card kept for its recompilation (Game.rom_removed), or a recompilation's own card, has no file to send.
        let has_file =
            game.source == SourceId::Rom && game.rom_removed.is_none() && !plays_only_recomp(&game);
        has_file.then_some((game, roms_root))
    }

    /// Fails (503) while the files of a game this PC offers are out of reach: the ROM folder, or the drive a folder in it
    /// is linked to, is not there. They may be any moment (a drive that connects after a restart), and the library keeps
    /// its games meanwhile, so the client is told to ask again.
    async fn files_in_reach(&self, game: &Game, roms_root: &Path) -> anyhow::Result<()> {
        let refuse = |code: &str| Err(SyncRefused::new(503, code, None).into());
        let root = tokio::fs::metadata(roms_root).await;
        if !root.is_ok_and(|root| root.is_dir()) {
            return refuse(ROMS_NOT_READY);
        }
        if behind_lost_link(&rom_game_path(game, roms_root)).await {
            return refuse(GAME_NOT_READY);
        }
        Ok(())
    }
}

#[async_trait]
impl HostHandlers for Handlers {
    fn info(&self) -> HostInfo {
        let Ok(inner) = self.inner() else {
            return HostInfo::default();
        };
        let st = inner.state();
        HostInfo {
            id: st.identity.clone(),
            name: inner.host_name.clone(),
            version: inner.deps.app_version.clone(),
            fingerprint: st
                .certificate
                .as_ref()
                .map(|c| c.fingerprint.clone())
                .unwrap_or_default(),
            // Not whether a PIN is showing: that would tell anyone on the port when to send wrong PINs.
            external_ip: st.host.port_forwarding.external_ip.clone(),
        }
    }

    async fn pair(&self, request: PairRequest) -> anyhow::Result<PairResult> {
        let inner = self.inner()?;
        let failed = |error: PairError| Ok(PairResult::Failed { error });
        let PairRequest {
            client_id,
            client_name,
            proof,
            address,
        } = request;
        let fingerprint = inner
            .state()
            .certificate
            .as_ref()
            .map(|c| c.fingerprint.clone());
        // Client ids end up in remote ids and file names on the other side; ours are UUIDs.
        let Some(fingerprint) = fingerprint.filter(|_| HOST_ID.is_match(&client_id)) else {
            return failed(PairError::NotPairing);
        };
        let result = inner
            .pairing
            .verify(&proof, &fingerprint, &client_id, Some(&address));
        let error = match result {
            PinVerifyResult::Ok => None,
            PinVerifyResult::Wrong => Some(PairError::WrongPin),
            PinVerifyResult::None => Some(PairError::NotPairing),
            PinVerifyResult::Expired => Some(PairError::Expired),
            PinVerifyResult::Locked => Some(PairError::Locked),
        };
        if let Some(error) = error {
            inner.emit_status();
            return failed(error);
        }
        // This PC is that computer's client already: it may not become its host too (it would see this PC's games).
        // Asked only after the PIN checked out, so nobody learns which computers this PC is a client of.
        if inner.store().get().hosts.iter().any(|h| h.id == client_id) {
            return failed(PairError::IsHost);
        }
        set_timer(&mut inner.state().pin_timer, None);
        let token = new_token();
        let at = iso(inner.now());
        let client = StoredClient {
            id: client_id,
            name: js_slice(&client_name, 128),
            token_hash: hash_token(&token),
            paired_at: at.clone(),
            last_seen: Some(at),
            address: Some(address),
        };
        inner
            .store()
            .update(Box::new(move |d| {
                d.clients.retain(|c| c.id != client.id);
                d.clients.push(client);
            }))
            .await?;
        inner.emit_status();
        let st = inner.state();
        Ok(PairResult::Ok {
            host_id: st.identity.clone(),
            host_name: inner.host_name.clone(),
            token,
            external_ip: st.host.port_forwarding.external_ip.clone(),
        })
    }

    async fn library(&self, ctx: &RequestContext) -> anyhow::Result<Vec<Value>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        // A computer this PC is a client of never sees this PC's games (the library goes host to client only).
        if inner.is_my_host(ctx) {
            return Ok(Vec::new());
        }
        let library = &inner.deps.library;
        let games = library.games();
        let shown: Vec<Game> = games
            .iter()
            .map(|g| offered_metadata(g, library.cloud_fields(g).as_ref()))
            .collect();
        // Each game's own IGDB score rides along beside the metadata (which has the metadata cloud's fields laid on).
        let own: HashMap<String, Game> = games.into_iter().map(|g| (g.id.clone(), g)).collect();
        let mut offer = host_offer(
            &shown,
            HostOfferOptions {
                rom_set_size: None,
                ra_hash: inner.deps.ra_hash.clone(),
                igdb_score: Some(Arc::new(move |g: &Game| {
                    offered_igdb_score(own.get(&g.id)?)
                })),
            },
        );
        // This PC's favourites only while it syncs them (a client shows them on host-only games), and when its games
        // were last played only while it syncs play time (a client's Recent row and Recently played go by it).
        let streaming = inner.settings().streaming;
        for g in &mut offer {
            if !streaming.sync_favorites {
                g.favorite = false;
                g.favorite_at = None;
            }
            if !streaming.sync_playtime {
                g.last_played = None;
            }
        }
        json_list(&offer)
    }

    async fn scan(&self, ctx: &RequestContext) -> anyhow::Result<()> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        if inner.is_my_host(ctx) {
            return Ok(());
        }
        {
            let now = inner.now();
            let mut st = inner.state();
            let just_ended = st
                .host_scan_ended_at
                .is_some_and(|ended| now - ended < HOST_SCAN_GAP_MS);
            if st.host_scan_running || just_ended {
                return Ok(());
            }
            st.host_scan_running = true;
        }
        let name = ctx.client.name.clone();
        inner.log.info(format!("{name} asked for a library scan"));
        let task = inner.clone();
        inner.spawn(async move {
            // One that broke off ends too: a later request scans again.
            match catch_panic_async(task.deps.scan.run(None)).await {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => task
                    .log
                    .warn(format!("library scan for {name} failed: {}", message(&err))),
                Err(_) => task.log.error(format!("library scan for {name} broke off")),
            }
            let now = task.now();
            let mut st = task.state();
            st.host_scan_running = false;
            st.host_scan_ended_at = Some(now);
        });
        Ok(())
    }

    async fn scan_status(&self, _ctx: &RequestContext) -> anyhow::Result<ScanStatus> {
        let running = self.inner()?.state().host_scan_running;
        Ok(ScanStatus { running })
    }

    async fn media(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        kind: MediaKindParam,
    ) -> anyhow::Result<Option<MediaResult>> {
        let inner = self.inner()?;
        if inner.is_my_host(ctx) {
            return Ok(None);
        }
        let url = inner
            .offered_game(game_id)
            .and_then(|game| inner.media_url(&game, kind))
            .filter(|url| url.starts_with("media://cache/"));
        let file = url.and_then(|url| (inner.deps.media_file)(&url));
        Ok(file.map(|file| MediaResult::File { file, mime: None }))
    }

    async fn rom_files(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        options: RomFilesOptions,
    ) -> anyhow::Result<Option<RomFileList>> {
        let inner = self.inner()?;
        let Some((game, roms_root)) = inner.sendable_rom(ctx, game_id) else {
            return Ok(None);
        };
        // An older client would download all of it, and then not list it.
        if is_installed_ps3_game(&game) && !options.ps3_installed {
            let text = tr!("mainStreaming.rom.updateClient", "title" => display_title(&game));
            return Err(SyncRefused::new(404, FILES_GONE, Some(text)).into());
        }
        // Before the list kept from a moment ago is used: its files may be out of reach by now.
        inner.files_in_reach(&game, &roms_root).await?;
        match inner.rom_set(&game, &roms_root).await {
            Ok(set) => {
                // An older client: without the areas it does not know (see HostHandlers::rom_files); it would put their
                // files inside its ROM folder.
                let unknown: Vec<&str> = [
                    (options.ps3_hdd, PS3_HDD_AREA),
                    (options.textures, TEXTURE_AREA),
                    (options.updates_dlc, UPDATES_DLC_AREA),
                ]
                .into_iter()
                .filter(|(known, _)| !known)
                .map(|(_, area)| area)
                .collect();
                Ok(Some(file_list(&without_areas(&set, &unknown))))
            }
            Err(err) => {
                inner
                    .log
                    .warn(format!("ROM files of {game_id}: {}", message(&err)));
                inner.files_in_reach(&game, &roms_root).await?;
                // Said apart from a plain "not found": an older host answers that while its files are out of reach too.
                let there = tokio::fs::metadata(rom_game_path(&game, &roms_root)).await;
                let text = match there {
                    Ok(_) => message(&err),
                    Err(_) => tr!("mainStreaming.stream.notInstalled", "name" => &inner.host_name),
                };
                Err(SyncRefused::new(404, FILES_GONE, Some(text)).into())
            }
        }
    }

    async fn rom_file(
        &self,
        ctx: &RequestContext,
        game_id: &str,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        let inner = self.inner()?;
        let Some((game, roms_root)) = inner.sendable_rom(ctx, game_id) else {
            return Ok(None);
        };
        let Ok(set) = inner.rom_set(&game, &roms_root).await else {
            inner.files_in_reach(&game, &roms_root).await?;
            return Ok(None);
        };
        let areas = inner.rom_areas().await;
        let opened = open_rom_file(&game, &roms_root, path, Some(&*set), &areas).await;
        match opened {
            Ok(file) => Ok(Some(file.path)),
            Err(_) => {
                inner.files_in_reach(&game, &roms_root).await?;
                Ok(None)
            }
        }
    }

    async fn prepare_stream(
        &self,
        ctx: &RequestContext,
        game_id: &str,
    ) -> anyhow::Result<PrepareResult> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        let name = inner.host_name.as_str();
        let refused =
            |error: PrepareError, message: String| Ok(PrepareResult::Failed { error, message });
        if inner.offered_game(game_id).is_none() {
            return refused(
                PrepareError::NotInstalled,
                tr!("mainStreaming.host.gameNotInstalledOn", "name" => name),
            );
        }
        let running = inner.deps.launcher.running();
        let pipe = inner.state().pipe.clone();
        let active = pipe.and_then(|pipe| pipe.active());
        if running.is_some_and(|running| running.game_id != game_id)
            || active.is_some_and(|active| active != game_id)
        {
            return refused(
                PrepareError::Busy,
                tr!("mainStreaming.host.busyOtherGame", "name" => name),
            );
        }
        let now = inner.now();
        let other_client = {
            let mut st = inner.state();
            // Another PC's stream, or its start in progress, is neither taken over nor ended from here.
            let other_client = st
                .streaming_client_id
                .as_ref()
                .is_some_and(|id| *id != ctx.client.id)
                || st
                    .armed
                    .as_ref()
                    .is_some_and(|a| a.client_id != ctx.client.id && a.expires_at >= now);
            if !other_client {
                // A new start: an older failure no longer describes it.
                st.launch_errors.remove(&ctx.client.id);
                st.armed = Some(Armed {
                    game_id: game_id.to_string(),
                    client_id: ctx.client.id.clone(),
                    client_name: ctx.client.name.clone(),
                    expires_at: now + ARM_MS,
                });
            }
            other_client
        };
        if other_client {
            return refused(
                PrepareError::Busy,
                tr!("mainStreaming.host.busyOtherClient", "name" => name),
            );
        }
        if let Err(err) = inner.ensure_sunshine_running().await {
            return refused(
                PrepareError::Sunshine,
                tr!("mainStreaming.host.notReady", "name" => name, "error" => message(&err)),
            );
        }
        inner.log.info(format!(
            "stream of {game_id} prepared for {}",
            ctx.client.name
        ));
        // Not refused: the ports may be forwarded by hand. The client adds this to its error if Moonlight fails.
        let ports_missing = {
            let st = inner.state();
            let pf = &st.host.port_forwarding;
            pf.state == StreamingHostStatusPortForwardingState::Mapped && pf.error.is_some()
        };
        let warning = (ports_missing && !is_lan_address(&ctx.address))
            .then(|| tr!("mainStreaming.host.portsWarning", "name" => name));
        Ok(PrepareResult::Ok {
            sunshine_port: SUNSHINE_DEFAULT_PORT as u16,
            warning,
        })
    }

    async fn stop_stream(&self, ctx: &RequestContext) -> anyhow::Result<()> {
        let inner = self.inner()?;
        // Only the caller's own start or stream: another paired PC's Stop never ends it.
        let own = {
            let mut st = inner.state();
            if st
                .armed
                .as_ref()
                .is_some_and(|a| a.client_id == ctx.client.id)
            {
                st.armed = None;
            }
            st.streaming_client_id.as_deref() == Some(ctx.client.id.as_str())
        };
        if !own {
            return Ok(());
        }
        if let Err(err) = inner.sunshine.close_app().await {
            inner
                .log
                .debug(format!("Sunshine close app: {}", message(&err)));
        }
        let pipe = inner.state().pipe.clone();
        if let Some(active) = pipe.and_then(|pipe| pipe.active()) {
            inner.deps.launcher.stop(&active).await;
        }
        Ok(())
    }

    async fn stream_status(&self, ctx: &RequestContext) -> anyhow::Result<StreamStatus> {
        let inner = self.inner()?;
        let kept = inner.state().launch_errors.remove(&ctx.client.id);
        let last_error = kept
            .filter(|e| inner.now() - e.at <= LAUNCH_ERROR_KEEP_MS)
            .map(|e| StreamLastError {
                game_id: e.game_id,
                message: e.message,
            });
        Ok(StreamStatus { last_error })
    }

    fn logins(&self, ctx: &RequestContext) -> anyhow::Result<Option<Value>> {
        let inner = self.inner()?;
        // Never to a PC that is this PC's own host, and only while sharing them is on.
        if inner.is_my_host(ctx) {
            return Ok(None);
        }
        let s = inner.settings();
        if !s.streaming.share_logins {
            return Ok(None);
        }
        Ok(Some(serde_json::to_value(logins_to_share(&s.scrapers))?))
    }

    async fn igdb_login(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<Value>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        let sharing = || inner.settings().streaming.share_logins;
        // Not with a PC that is this PC's own host (a pairing both ways), and only while sharing logins is on here.
        if inner.deps.igdb_login.is_none() || inner.is_my_host(ctx) || !sharing() {
            return Ok(None);
        }
        // A pair being typed here is neither replaced nor handed out (answered like sharing off: nothing changes).
        if inner.igdb_editing() {
            return Ok(None);
        }
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        if let Some(theirs) = parse_igdb_login(body, t, whole_ms(their_now - t as f64)) {
            let _one_at_a_time = inner.igdb_turn.lock().await;
            inner
                .decide_igdb_login(&theirs, true, &ctx.client.name)
                .await;
        }
        if !sharing() {
            return Ok(None);
        }
        let wire = igdb_login_wire(&inner.own_igdb(), inner.now());
        Ok(Some(serde_json::to_value(wire)?))
    }

    fn review_scores(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<HostReviewScoresAnswer>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        // Not with a PC that is this PC's own host (it gets none of this PC's games).
        let Some(fill_review_scores) = inner
            .deps
            .fill_review_scores
            .as_ref()
            .filter(|_| !inner.is_my_host(ctx))
        else {
            return Ok(None);
        };
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        let scores = parse_synced_scores(part(body, "scores"), t, whole_ms(their_now - t as f64));
        // Only a game this PC offers, that has no score of its own.
        let fills: Vec<SyncedIgdbFill> = scores
            .unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                let game = inner.offered_game(&entry.id)?;
                accepts_synced_igdb_score(&game).then(|| {
                    SyncedIgdbFill::from(&IgdbScoreFill {
                        game_id: game.id,
                        entry,
                    })
                })
            })
            .collect();
        let taken = if fills.is_empty() {
            0
        } else {
            fill_review_scores(fills).len()
        };
        if taken > 0 {
            inner.log.info(format!(
                "IGDB review scores taken from {}: {}",
                ctx.client.name,
                counted(taken, "game")
            ));
        }
        Ok(Some(HostReviewScoresAnswer {
            taken: taken as i64,
            now: inner.now(),
        }))
    }

    async fn steam_achievements(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<HostSteamAchievementsAnswer>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        // Not with a PC that is this PC's own host (the exchange runs from the client's side of each pair).
        let Some(sync) = inner
            .deps
            .steam_achievements
            .as_ref()
            .filter(|_| !inner.is_my_host(ctx))
        else {
            return Ok(None);
        };
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        let since = their_clock(body.get("since"), 0.0).max(0.0) as i64;
        let their_id = parse_steam_id(part(body, "steamId64"));
        let theirs = parse_steam_reads(part(body, "reads"), t, whole_ms(their_now - t as f64))
            .unwrap_or_default();
        // The account is checked again as they are taken (a sign-out meanwhile takes no counts).
        let taken = if theirs.is_empty() {
            0
        } else {
            (sync.take)(theirs, their_id.clone()).await
        };
        if taken > 0 {
            inner.log.info(format!(
                "Steam achievements taken from {}: {}",
                ctx.client.name,
                counted(taken, "game")
            ));
        }
        let mine = (sync.identity)().await;
        let same = same_steam_account(mine.as_deref(), their_id.as_deref());
        let own = (sync.reads)(since).await;
        // `up_to`: this PC's stamp the client asks "after" next time (a read saved later, or taken from another PC to
        // pass on, gets a larger one).
        Ok(Some(HostSteamAchievementsAnswer {
            reads: json_list(&steam_reads_to_send(&own.reads, same))?,
            up_to: own.up_to,
            steam_id64: mine,
            taken: taken as i64,
            now: inner.now(),
        }))
    }

    fn library_tabs(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<HostLibraryTabsAnswer>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        // Not with a PC that is this PC's own host (a pairing both ways), and only while the sync is on here.
        let loaded = inner.state().tabs_loaded;
        let Some(tabs_sync) = inner
            .tabs_sync
            .as_ref()
            .filter(|_| loaded && !inner.is_my_host(ctx))
        else {
            return Ok(None);
        };
        if !inner.settings().streaming.sync_library_tabs {
            return Ok(None);
        }
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        tabs_sync.offer(
            part(body, "doc"),
            TabsOfferFrom {
                name: ctx.client.name.clone(),
                is_host: false,
                skew_ms: Some(whole_ms(their_now - t as f64)),
            },
        );
        let Some(doc) = tabs_sync.doc() else {
            return Ok(None);
        };
        Ok(Some(HostLibraryTabsAnswer {
            doc: serde_json::to_value(doc)?,
            now: inner.now(),
        }))
    }

    fn favorites(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<HostFavoritesAnswer>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        let library = &inner.deps.library;
        // Not with a PC that is this PC's own host (a pairing both ways), and only while the sync is on here.
        if !library.has(OptionalLibraryPart::SetSyncedFavorite) || inner.is_my_host(ctx) {
            return Ok(None);
        }
        if !inner.settings().streaming.sync_favorites {
            return Ok(None);
        }
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        let entries = parse_favorite_entries(part(body, "entries"), t, their_now - t as f64)
            .unwrap_or_default();
        let mut taken = 0;
        for e in entries {
            // Only a game this PC offers (a hidden or uninstalled one is not the caller's to change).
            let Some(game) = inner.offered_game(&e.id) else {
                continue;
            };
            let mine = FavoriteState {
                favorite: game.favorite,
                at: favorite_at_ms(&game),
            };
            if pick_favorite(&mine, &e.state(), false) != FavoritePick::Theirs {
                continue;
            }
            if library.set_synced_favorite(&game.id, e.favorite, e.at) {
                taken += 1;
            }
        }
        if taken > 0 {
            inner.log.info(format!(
                "Favourites taken from {}: {}",
                ctx.client.name,
                counted(taken, "game")
            ));
        }
        Ok(Some(HostFavoritesAnswer {
            entries: json_list(&inner.offered_favorites())?,
            now: inner.now(),
        }))
    }

    fn playtime(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<HostPlaytimeAnswer>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        let library = &inner.deps.library;
        // Not with a PC that is this PC's own host (a pairing both ways), and only while the sync is on here.
        if !inner.library_has_sessions() || inner.is_my_host(ctx) {
            return Ok(None);
        }
        if !inner.settings().streaming.sync_playtime {
            return Ok(None);
        }
        let t = inner.now();
        let their_now = their_clock(body.get("now"), t as f64);
        let skew = their_now - t as f64;
        // The caller's sessions: of games this PC offers (a hidden or uninstalled one is not the caller's to change).
        let mut took = 0;
        if let Some(sessions) = body.get("sessions") {
            let add: Vec<SyncedSession> = parse_wire_sessions(sessions, t, skew)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|s| {
                    let game = inner.offered_game(&s.game)?;
                    Some(synced_session(s, game.id))
                })
                .collect();
            if !add.is_empty() {
                took = library.add_synced_sessions(&add, &ctx.client.id);
            }
            if took > 0 {
                inner.log.info(format!(
                    "Play time taken from {}: {}",
                    ctx.client.name,
                    counted(took, "session")
                ));
            }
        }
        // This PC's sessions of the games the caller asks for (never those taken from the caller), a page at a time.
        let mut offered_as: HashMap<String, String> = HashMap::new();
        for id in parse_game_ids(part(body, "games")).unwrap_or_default() {
            if let Some(game) = inner.offered_game(&id) {
                offered_as.entry(game.id).or_insert(id);
            }
        }
        // The caller's last played of the store games this PC does not offer (no session can cross for those), and the
        // other PCs' for it: recency_relay.rs.
        let recent = body
            .get("recent")
            .and_then(|raw| inner.relay_recency(ctx, raw, body.get("want"), t, their_now));
        let after = parse_cursor(part(body, "after"));
        let SessionsAfter { page, next, more } = if offered_as.is_empty() {
            SessionsAfter {
                page: Vec::new(),
                next: after,
                more: false,
            }
        } else {
            sessions_after(
                &library.all_sessions(),
                |s| {
                    s.from.as_deref() != Some(ctx.client.id.as_str())
                        && offered_as.contains_key(&s.game_id)
                },
                after.as_ref(),
                None,
            )
        };
        let page: Vec<WireSession> = page
            .iter()
            .filter_map(|s| {
                let game = offered_as.get(&s.game_id)?;
                Some(to_wire(s, game, library.get_game(&s.game_id).as_ref()))
            })
            .collect();
        Ok(Some(HostPlaytimeAnswer {
            took: took as i64,
            sessions: json_list(&page)?,
            next: serde_json::to_value(next)?,
            more,
            now: inner.now(),
            recent: recent.map(|entries| json_list(&entries)).transpose()?,
        }))
    }

    async fn achievements(
        &self,
        ctx: &RequestContext,
        game_id: &str,
    ) -> anyhow::Result<Option<Value>> {
        let inner = self.inner()?;
        inner.touch_client(ctx);
        // Not to a PC that is this PC's own host (it gets none of this PC's games), and only of a game this PC offers.
        let Some(achievements) = inner
            .deps
            .achievements
            .as_ref()
            .filter(|_| !inner.is_my_host(ctx))
        else {
            return Ok(None);
        };
        let Some(game) = inner.offered_game(game_id) else {
            return Ok(None);
        };
        let info = achievements.get(&game.id).await;
        Ok(info.map(serde_json::to_value).transpose()?)
    }

    async fn moonlight_pair(
        &self,
        ctx: &RequestContext,
        pin: Option<&str>,
    ) -> anyhow::Result<HostMoonlightPairAnswer> {
        let inner = self.inner()?;
        let failed = |error: String| {
            Ok(HostMoonlightPairAnswer {
                ok: false,
                error: Some(error),
            })
        };
        // Only the PIN the authenticated client sent: it made a fresh one for this pairing.
        let Some(pin) = pin.filter(|pin| is_moonlight_pin(pin)) else {
            return failed(tr!("mainStreaming.host.pinNeeded"));
        };
        if let Err(err) = inner.ensure_sunshine_running().await {
            return failed(tr!(
                "mainStreaming.host.notReadyLower",
                "name" => inner.host_name.as_str(),
                "error" => message(&err)
            ));
        }
        let ok = inner
            .sunshine
            .approve_pairing(ApprovePairingOptions {
                client_address: ctx.address.clone(),
                pin: pin.to_string(),
                name: ctx.client.name.clone(),
                timeout_ms: Some(90_000),
                signal: None,
            })
            .await?;
        if ok {
            Ok(HostMoonlightPairAnswer {
                ok: true,
                error: None,
            })
        } else {
            failed(tr!("mainStreaming.host.pairingTimeout"))
        }
    }

    async fn unpair(&self, ctx: &RequestContext) -> anyhow::Result<()> {
        let inner = self.inner()?;
        inner.forget_client(&ctx.client.id).await?;
        inner.emit_status();
        Ok(())
    }

    async fn emulation_manifest(&self, ctx: &RequestContext) -> anyhow::Result<EmulationManifest> {
        let inner = self.inner()?;
        let (sync, root, scope) = inner.emulation_guard(ctx)?;
        sync.host.manifest(root, &scope).await.map_err(|err| {
            match err.downcast_ref::<ScanError>() {
                Some(scan) => SyncRefused::new(503, "folder", Some(scan.message.clone())).into(),
                None => err,
            }
        })
    }

    async fn emulation_file(
        &self,
        ctx: &RequestContext,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        let inner = self.inner()?;
        let (sync, root, scope) = inner.emulation_guard(ctx)?;
        Ok(sync.host.file(root, &scope, path).await)
    }

    async fn emulation_upload(
        &self,
        ctx: &RequestContext,
        upload: EmulationUpload,
    ) -> anyhow::Result<()> {
        let inner = self.inner()?;
        let (sync, root, _) = inner.emulation_guard(ctx)?;
        let EmulationUpload {
            id,
            offset,
            total,
            data,
        } = upload;
        sync.host
            .upload_chunk(&ctx.client.id, root, &id, offset, total, &data)
            .await
    }

    async fn emulation_commit(
        &self,
        ctx: &RequestContext,
        commit: EmulationCommit,
    ) -> anyhow::Result<()> {
        let inner = self.inner()?;
        let (sync, root, scope) = inner.emulation_guard(ctx)?;
        sync.host
            .commit(&ctx.client.id, root, &scope, &commit)
            .await?;
        inner.emulation_files_changed(vec![commit.path]);
        Ok(())
    }

    async fn emulation_delete(
        &self,
        ctx: &RequestContext,
        request: EmulationDelete,
    ) -> anyhow::Result<()> {
        let inner = self.inner()?;
        let (sync, root, scope) = inner.emulation_guard(ctx)?;
        sync.host
            .remove(&ctx.client.id, root, &scope, &request)
            .await?;
        inner.emulation_files_changed(vec![request.path]);
        Ok(())
    }
}
