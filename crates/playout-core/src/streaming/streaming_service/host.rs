//! The host side: what this PC offers its paired clients, and hosting itself (the listeners, the router's port
//! forwarding, Sunshine), switched by Settings > Streaming.

use super::*;

/// A ROM set as built: `ids_complete` false when the game id lookup for its texture packs was cut short.
pub(super) struct BuiltSet {
    pub set: RomFileSet,
    pub ids_complete: bool,
}

/// The set's files with their total.
fn set_of(files: Vec<RomFile>) -> RomFileSet {
    let total_bytes = files.iter().map(|f| f.size).sum();
    RomFileSet { files, total_bytes }
}

/// Fails unless `set` holds the installed PS3 game itself: its folder may not be in the hard drive in use, or hold more
/// files than are listed.
fn whole_installed_game(game: &Game, set: &RomFileSet) -> anyhow::Result<()> {
    if set.files.len() >= MAX_HDD_FILES {
        return Err(anyhow!(tr!("mainStreaming.rom.tooManyFiles")));
    }
    let program = format!("{}/USRDIR/EBOOT.BIN", game.external_id);
    if !set
        .files
        .iter()
        .any(|f| f.path.eq_ignore_ascii_case(&program))
    {
        return Err(anyhow!(tr!("mainStreaming.rom.noFiles")));
    }
    Ok(())
}

pub(super) fn in_area(path: &str, area: &str) -> bool {
    path.to_lowercase()
        .starts_with(&format!("{}/", area.to_lowercase()))
}

pub(super) fn is_texture_entry(path: &str) -> bool {
    in_area(path, TEXTURE_AREA)
}

/// A game's updates or DLC in a host's list: its PS3 HDD files, or its Switch / Xbox 360 Updates and DLC files.
pub(super) fn is_updates_entry(path: &str) -> bool {
    in_area(path, PS3_HDD_AREA) || in_area(path, UPDATES_DLC_AREA)
}

/// `set` with an area's files added (`<area>/<path>`; one the set has already is left out).
fn with_area_files(
    set: &RomFileSet,
    area: &str,
    extra: impl IntoIterator<Item = (String, i64, Option<i64>)>,
) -> RomFileSet {
    let mut seen: HashSet<String> = set.files.iter().map(|f| f.path.to_lowercase()).collect();
    let mut files = set.files.clone();
    for (path, size, mtime_ms) in extra {
        let path = format!("{area}/{path}");
        if !seen.insert(path.to_lowercase()) {
            continue;
        }
        files.push(RomFile {
            path,
            size,
            mtime_ms,
        });
    }
    set_of(files)
}

/// `set` without the files of `areas`; the same set when it has none of them.
pub(super) fn without_areas(set: &Arc<RomFileSet>, areas: &[&str]) -> Arc<RomFileSet> {
    let files: Vec<RomFile> = set
        .files
        .iter()
        .filter(|f| !areas.iter().any(|area| in_area(&f.path, area)))
        .cloned()
        .collect();
    if files.len() == set.files.len() {
        set.clone()
    } else {
        Arc::new(set_of(files))
    }
}

/// `basename`.
fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A ROM game as updates_dlc.rs matches it: its system, its ROM, its names.
fn updates_dlc_ref(g: &Game, roms_root: &Path) -> Option<UpdatesDlcGame> {
    let system_id = emulator_system(g)?;
    if g.source != SourceId::Rom || g.remote.is_some() || g.rom_removed.is_some() {
        return None;
    }
    let titles = std::iter::once(&g.title)
        .chain(&g.user.title_override)
        .filter(|t| !t.is_empty())
        .cloned()
        .collect();
    Some(UpdatesDlcGame {
        id: g.id.clone(),
        system_id: system_id.to_string(),
        rom_path: rom_game_path(g, roms_root),
        titles: Some(titles),
        ids: None,
    })
}

/// The ROM system a game is emulated as, or None for a game no emulator plays.
pub(super) fn emulator_system(g: &Game) -> Option<&str> {
    match &g.launch {
        LaunchSpec::Emulator { system_id, .. } => Some(system_id),
        _ => None,
    }
}

/// How the mapping of one port ended: `Stale` when hosting went off meanwhile (the mapping is gone again).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mapped {
    Yes,
    Stale,
}

impl Inner {
    /// A stream's start of a card kept for its recompilation (StreamingServiceDeps.launch_kept).
    async fn kept_launch(&self, game: &Game) -> Result<(), String> {
        let Some(launch_kept) = &self.deps.launch_kept else {
            return Err(tr!("mainStreaming.stream.imageInRecycleBin"));
        };
        match launch_kept(game).await {
            LaunchKeptResult::Ok => Ok(()),
            LaunchKeptResult::Failed { message } => Err(message),
        }
    }

    /// As a host, a client's last played of the store games this PC does not offer (`raw`, unchecked, on its clock
    /// `their_now`): kept for the other clients in the relay table, never written to this PC's library (a game this PC
    /// does not offer is not the caller's to change). The answer, for the games the caller named only (`want`,
    /// unchecked, and those it sent a date of): what the other PCs know of them, this PC's own records among them
    /// (never a hidden game's, nor one it offers: that one's play crosses as sessions). A game the caller did not name
    /// is never told: what another PC owns and plays is not every paired PC's to know. None when `raw` is no valid
    /// list.
    pub(super) fn relay_recency(
        &self,
        ctx: &RequestContext,
        raw: &Value,
        want: Option<&Value>,
        t: i64,
        their_now: f64,
    ) -> Option<Vec<RecencyEntry>> {
        let theirs = parse_recency(raw, t, their_now - t as f64)?;
        self.recency_relay.take(&theirs, &ctx.client.id);
        let mut wanted = parse_wanted(want);
        wanted.extend(theirs.iter().map(|e| e.game.clone()));
        let mine = own_recency(&self.deps.library.games(), |g| {
            wanted.contains(&g.id) && self.offered_game(&g.id).is_none()
        });
        let mut entries = self.recency_relay.entries_for(&ctx.client.id, &wanted);
        entries.extend(mine);
        Some(latest_recency(&entries, None))
    }

    /// The game when this PC offers it (installed store game or ROM, not hidden), else None.
    pub(super) fn offered_game(&self, game_id: &str) -> Option<Game> {
        let library = &self.deps.library;
        // A game added by its .exe is offered under a stand-in id (offered_id: no path leaves this PC).
        let game = library.get_game(game_id).or_else(|| {
            if !game_id.starts_with("manual:") {
                return None;
            }
            library
                .games()
                .into_iter()
                .find(|g| g.source == SourceId::Manual && offered_id(g) == game_id)
        })?;
        let offered =
            !host_offer(std::slice::from_ref(&game), HostOfferOptions::default()).is_empty();
        offered.then_some(game)
    }

    /// Every game this PC offers that is a favourite or whose favourite changed, by its offered id (the favourites
    /// sync's answer; at most MAX_FAVORITE_ENTRIES).
    pub(super) fn offered_favorites(&self) -> Vec<FavoriteEntry> {
        host_offer(&self.deps.library.games(), HostOfferOptions::default())
            .iter()
            .filter_map(|g| {
                let at = favorite_at_ms(g);
                (g.favorite || at != 0).then(|| FavoriteEntry {
                    id: g.id.clone(),
                    favorite: g.favorite,
                    at,
                })
            })
            .take(MAX_FAVORITE_ENTRIES)
            .collect()
    }

    /// The caller is a computer this PC is itself a client of: it does not get this PC's library.
    pub(super) fn is_my_host(&self, ctx: &RequestContext) -> bool {
        self.store()
            .get()
            .hosts
            .iter()
            .any(|h| h.id == ctx.client.id)
    }

    pub(super) fn auth(&self, token: &str) -> Option<ClientRecord> {
        self.store()
            .get()
            .clients
            .into_iter()
            .find(|c| token_matches(token, &c.token_hash))
            .map(|c| ClientRecord {
                id: c.id,
                name: c.name,
            })
    }

    /// Remember when and from where a client was last seen (written at most once a minute per client).
    pub(super) fn touch_client(self: &Arc<Self>, ctx: &RequestContext) {
        let t = self.now();
        {
            let mut st = self.state();
            let last = st.last_seen_written.get(&ctx.client.id).copied();
            if t - last.unwrap_or(0) < 60_000 {
                return;
            }
            st.last_seen_written.insert(ctx.client.id.clone(), t);
        }
        let inner = self.clone();
        let (id, address) = (ctx.client.id.clone(), ctx.address.clone());
        self.spawn(async move {
            let saved = inner
                .store()
                .update(Box::new(move |d| {
                    if let Some(c) = d.clients.iter_mut().find(|x| x.id == id) {
                        c.last_seen = Some(iso(t));
                        c.address = Some(address);
                    }
                }))
                .await;
            match saved {
                Ok(()) => inner.emit_status(),
                Err(err) => inner
                    .log
                    .debug(format!("saving when a client was seen: {err}")),
            }
        });
    }

    pub(super) fn media_url(&self, game: &Game, kind: MediaKindParam) -> Option<String> {
        let custom = |k: MediaKind| {
            game.user
                .custom_media
                .as_ref()
                .and_then(|m| m.get(&k))
                .filter(|v| !v.is_empty())
                .cloned()
        };
        let media = &game.media;
        match kind {
            MediaKindParam::Screenshot(n) => media.screenshots.as_ref()?.get(n as usize).cloned(),
            MediaKindParam::Cover => custom(MediaKind::Cover).or_else(|| media.cover.clone()),
            MediaKindParam::Hero => custom(MediaKind::Hero).or_else(|| media.hero.clone()),
            MediaKindParam::Logo => custom(MediaKind::Logo).or_else(|| media.logo.clone()),
            MediaKindParam::Icon => custom(MediaKind::Icon).or_else(|| media.icon.clone()),
        }
    }

    pub(super) async fn rom_set(
        self: &Arc<Self>,
        game: &Game,
        roms_root: &Path,
    ) -> anyhow::Result<Arc<RomFileSet>> {
        let hdd = match self.emulation_root() {
            Some(root) => Some(active_ps3_hdd_dir(root).await),
            None => None,
        };
        let key = format!(
            "{}|{}",
            game.id,
            hdd.as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default()
        );
        let build = {
            let now = self.now();
            let mut st = self.state();
            let cached = st.rom_sets.get(&game.id).cloned();
            if let Some(cached) = &cached {
                if now - cached.at < cached.ttl && cached.hdd == hdd {
                    return Ok(cached.set.clone());
                }
            }
            match st.rom_set_builds.get(&key) {
                Some(running) => running.clone(),
                None => {
                    let inner = self.clone();
                    let (game, roms_root, build_key) =
                        (game.clone(), roms_root.to_path_buf(), key.clone());
                    // Runs on its own: a caller that goes away does not stop it for the others. Its end takes the
                    // state's lock, so it cannot come before the entry below is in place.
                    let build = self.share(async move {
                        // One that broke off is not kept: the next request builds the set again.
                        let work = inner.build_rom_set(&game, &roms_root, hdd, cached);
                        let built = catch_panic_async(work)
                            .await
                            .unwrap_or_else(|_| Err(anyhow!("reading the game's files broke off")));
                        inner.state().rom_set_builds.remove(&build_key);
                        built
                    });
                    st.rom_set_builds.insert(key, build.clone());
                    build
                }
            }
        };
        build.await.map_err(anyhow::Error::from)
    }

    async fn build_rom_set(
        self: &Arc<Self>,
        game: &Game,
        roms_root: &Path,
        hdd: Option<PathBuf>,
        cached: Option<CachedRomSet>,
    ) -> anyhow::Result<Arc<RomFileSet>> {
        // A game installed in RPCS3's hard drive is outside the ROM folder: all of it is in the PS3 HDD's part.
        let installed = is_installed_ps3_game(game);
        let own = if installed {
            set_of(Vec::new())
        } else {
            rom_file_set(game, roms_root, RomFileSetOptions::default()).await?
        };
        let set = self.with_ps3_hdd(game, roms_root, own).await;
        if installed {
            whole_installed_game(game, &set)?;
        }
        let set = self.with_updates_dlc(game, roms_root, set).await;
        let built = self.with_texture_packs(game, roms_root, set).await;
        let mut set = built.set;
        // A set that lost its texture packs only because the id could not be read this time keeps the last set's.
        if let Some(cached) = cached.filter(|_| !built.ids_complete) {
            if !set.files.iter().any(|f| is_texture_entry(&f.path)) {
                let seen: HashSet<String> =
                    set.files.iter().map(|f| f.path.to_lowercase()).collect();
                let kept: Vec<RomFile> = cached
                    .set
                    .files
                    .iter()
                    .filter(|f| is_texture_entry(&f.path) && !seen.contains(&f.path.to_lowercase()))
                    .cloned()
                    .collect();
                if !kept.is_empty() {
                    let mut files = set.files;
                    files.extend(kept);
                    set = set_of(files);
                }
            }
        }
        let set = Arc::new(set);
        let at = self.now();
        self.state().rom_sets.insert(
            game.id.clone(),
            CachedRomSet {
                set: set.clone(),
                at,
                hdd,
                ttl: if built.ids_complete {
                    ROM_SET_CACHE_MS
                } else {
                    ROM_SET_INCOMPLETE_CACHE_MS
                },
            },
        );
        Ok(set)
    }

    /// The PS3 HDD (Emulation\Updates and DLC\PS3), as a set's files outside the ROM folder are named on the wire
    /// ('PS3 HDD/dev_hdd0/...', PS3_HDD_AREA): a client puts them in its own Updates and DLC\PS3\dev_hdd0 (or in its
    /// old roms\PS3 HDD while RPCS3 still uses that one: active_ps3_hdd_dir).
    pub(super) async fn rom_areas(&self) -> Vec<RomArea> {
        let Some(root) = self.emulation_root() else {
            return Vec::new();
        };
        vec![
            RomArea {
                name: PS3_HDD_AREA.to_string(),
                dir: active_ps3_hdd_dir(&root).await,
                allows: Some(Arc::new(|segments: &[String]| {
                    is_ps3_hdd_transfer_path(segments)
                })),
                ..Default::default()
            },
            RomArea {
                name: TEXTURE_AREA.to_string(),
                dir: texture_packs_dir(&root),
                allows: Some(Arc::new(|segments: &[String]| {
                    is_texture_pack_transfer_path(segments)
                })),
                // A texture file already on this PC (its own pack, or one edited here) is never replaced.
                keep_existing: Some(true),
                ..Default::default()
            },
            RomArea {
                // A Switch / Xbox 360 game's updates and DLC ('Updates and DLC/Switch/...'): this PC's own Updates and
                // DLC.
                name: UPDATES_DLC_AREA.to_string(),
                dir: updates_dlc_dir(&root),
                allows: Some(Arc::new(|segments: &[String]| {
                    is_updates_dlc_transfer_path(segments)
                })),
                // A copy of the same size already here (copied by hand) is kept; a newer one too (mtime_ms).
                keep_same_size: Some(true),
                label: Some(tr!("mainStreaming.download.updatesDlcFolder")),
                // Extras: after the game, and one that cannot come (no room, the host still writing it) never fails the
                // game's download (the catch-up fetches it later).
                optional: Some(true),
                ..Default::default()
            },
        ]
    }

    /// A Switch or Xbox 360 game's set also holds its updates and DLC: the entries of Emulation\Updates and DLC\Switch
    /// / \Xbox360 that belong to it by title id or by a similar name (updates_dlc.rs; the library's other games of the
    /// system keep theirs), sent as 'Updates and DLC/Switch/...' for the client's own Updates and DLC.
    async fn with_updates_dlc(&self, game: &Game, roms_root: &Path, set: RomFileSet) -> RomFileSet {
        let (Some(own), Some(root)) = (updates_dlc_ref(game, roms_root), self.emulation_root())
        else {
            return set;
        };
        if own.system_id != "switch" && own.system_id != "xbox360" {
            return set;
        }
        let others: Vec<UpdatesDlcGame> = self
            .deps
            .library
            .games()
            .iter()
            .filter(|g| g.id != game.id)
            .filter_map(|g| updates_dlc_ref(g, roms_root))
            .filter(|g| g.system_id == own.system_id)
            .collect();
        let warn = |m: &str| {
            self.log
                .warn(format!("updates and DLC of {}: {m}", game.title));
        };
        let extra = updates_dlc_files(&own, &root, &others, Some(&warn), None).await;
        if extra.is_empty() {
            return set;
        }
        let out = with_area_files(
            &set,
            UPDATES_DLC_AREA,
            extra
                .into_iter()
                .map(|f| (f.path, f.size as i64, Some(f.mtime_ms))),
        );
        if out.files.len() > set.files.len() {
            self.log.info(format!(
                "updates and DLC: {} file(s) go with {}",
                out.files.len() - set.files.len(),
                game.title
            ));
        }
        out
    }

    /// A ROM game's set also holds its texture packs: the folders of Emulation\texturepacks\<emulator> named after its
    /// serial or id ('Texture Packs/pcsx2/SLUS-20777/...', texture_packs.rs), which a client puts in its own
    /// texturepacks. A game whose id cannot be found goes without them.
    async fn with_texture_packs(&self, game: &Game, roms_root: &Path, set: RomFileSet) -> BuiltSet {
        let complete = |set| BuiltSet {
            set,
            ids_complete: true,
        };
        let (Some(system_id), Some(root)) = (emulator_system(game), self.emulation_root()) else {
            return complete(set);
        };
        let Some(kind) = game_id_kind_of(system_id) else {
            return complete(set);
        };
        let tex_dir = texture_packs_dir(&root);
        let rom_path = rom_game_path(game, roms_root);
        // Bounded: past the deadline the image reads stop, and the game goes with what its file and folder names give
        // rather than hold the list. The outer limit is only a backstop above it (a stuck disk).
        let deadline_ms = self.deps.game_id_timeout_ms.unwrap_or(GAME_ID_TIMEOUT_MS);
        let deadline = CancellationToken::new();
        let timer = {
            let deadline = deadline.clone();
            tokio::spawn(async move {
                sleep_ms(deadline_ms).await;
                deadline.cancel();
            })
        };
        let read = timeout(
            Duration::from_millis(deadline_ms + GAME_ID_BACKSTOP_MS),
            self.game_ids.ids_checked(&rom_path, kind, Some(deadline)),
        )
        .await;
        timer.abort();
        match read {
            Ok(read) => BuiltSet {
                set: self
                    .add_texture_packs(game, set, &tex_dir, system_id, &read.ids)
                    .await,
                ids_complete: read.complete,
            },
            Err(_) => {
                self.log.warn(format!(
                    "texture packs of {}: reading the game id took too long",
                    game.title
                ));
                let folder = rom_path.parent().map(base_name).unwrap_or_default();
                let ids: Vec<String> = [base_name(&rom_path), folder]
                    .iter()
                    .flat_map(|name| ids_from_name(name, kind))
                    .collect();
                BuiltSet {
                    set: self
                        .add_texture_packs(game, set, &tex_dir, system_id, &ids)
                        .await,
                    ids_complete: false,
                }
            }
        }
    }

    async fn add_texture_packs(
        &self,
        game: &Game,
        set: RomFileSet,
        tex_dir: &Path,
        system_id: &str,
        ids: &[String],
    ) -> RomFileSet {
        if ids.is_empty() {
            return set;
        }
        let extra = texture_pack_files(tex_dir, system_id, ids).await;
        if extra.is_empty() {
            return set;
        }
        let out = with_area_files(
            &set,
            TEXTURE_AREA,
            extra.into_iter().map(|f| (f.path, f.size as i64, None)),
        );
        self.log.info(format!(
            "texture packs: {} file(s) of {} go with {}",
            out.files.len() - set.files.len(),
            ids.join(", "),
            game.title
        ));
        out
    }

    /// A PS3 game's set also holds what RPCS3 installed for it in the PS3 HDD (its updates, DLC and their licenses), so
    /// the client gets them with the game. A game whose serial cannot be read goes without them.
    async fn with_ps3_hdd(&self, game: &Game, roms_root: &Path, set: RomFileSet) -> RomFileSet {
        let Some(root) = self
            .emulation_root()
            .filter(|_| emulator_system(game) == Some("ps3"))
        else {
            return set;
        };
        let ids = ps3_title_ids(rom_game_path(game, roms_root), None).await;
        let own_folder = Some(game)
            .filter(|game| is_installed_ps3_game(game))
            .and_then(|game| installed_ps3_folder(&game.external_id));
        if ids.is_empty() && own_folder.is_none() {
            self.log.info(format!(
                "PS3 HDD: no serial found for {}; its updates and DLC are not offered",
                game.title
            ));
            return set;
        }
        let extra = ps3_hdd_files_with(active_ps3_hdd_dir(&root).await, &ids, own_folder).await;
        let out = with_area_files(
            &set,
            PS3_HDD_AREA,
            extra
                .into_iter()
                .map(|f| (f.path, f.size as i64, Some(f.mtime_ms))),
        );
        if out.files.len() > set.files.len() {
            self.log.info(format!(
                "PS3 HDD: {} file(s) of {} go with {}",
                out.files.len() - set.files.len(),
                ids.join(", "),
                game.title
            ));
        }
        out
    }

    pub(super) async fn ensure_sunshine_running(&self) -> anyhow::Result<()> {
        if self.sunshine.running() {
            return Ok(());
        }
        if !self.settings().streaming.host_enabled {
            return Err(anyhow!(tr!("mainStreaming.host.turnedOff")));
        }
        self.sunshine.start().await?;
        self.revoke_sunshine_pairings().await;
        Ok(())
    }

    /// A removed client must not keep its Moonlight pairing with Sunshine: it could point Moonlight at Sunshine
    /// directly. Sunshine forgets every Moonlight client; the PCs still paired with PlayOut pair Moonlight again on
    /// their own when they next stream. Without a running Sunshine the revocation is saved and done right after its next
    /// start.
    async fn revoke_sunshine_pairings(&self) {
        if self.store().get().sunshine_unpair_pending != Some(true) || !self.sunshine.running() {
            return;
        }
        let revoked = async {
            self.sunshine.unpair_all().await?;
            self.log.info("Sunshine: Moonlight pairings revoked");
            self.store()
                .update(Box::new(|d| d.sunshine_unpair_pending = Some(false)))
                .await
        }
        .await;
        if let Err(err) = revoked {
            self.log.warn(format!(
                "Sunshine: could not revoke Moonlight pairings (retried at its next start): {err}"
            ));
        }
    }

    /// Drop a paired client (Settings' Remove, or its own /v1/unpair) and revoke its Moonlight pairing with Sunshine.
    pub(super) async fn forget_client(&self, client_id: &str) -> anyhow::Result<()> {
        let id = client_id.to_string();
        self.store()
            .update(Box::new(move |d| {
                d.clients.retain(|c| c.id != id);
                d.sunshine_unpair_pending = Some(true);
            }))
            .await?;
        // The last played dates it sent for the other clients (recency_relay.rs) go with it.
        self.recency_relay.forget(client_id);
        {
            let mut st = self.state();
            st.last_seen_written.remove(client_id);
            st.launch_errors.remove(client_id);
            if st.armed.as_ref().is_some_and(|a| a.client_id == client_id) {
                st.armed = None;
            }
        }
        if let (Some(sync), Some(root)) = (&self.emulation_sync, self.emulation_root()) {
            sync.host.forget_client(client_id, root).await;
        }
        self.revoke_sunshine_pairings().await;
        Ok(())
    }

    // --- the Emulation folder sync, host side ---------------------------------------------------------------------

    /// This PC's Emulation folder, as it is now; None without the sync's folder (tests).
    pub(super) fn emulation_root(&self) -> Option<PathBuf> {
        self.deps.emulation_dir.as_ref().map(|dir| dir())
    }

    /// What is left out of the Emulation folder `root`, as this PC has it now.
    pub(super) fn emulation_scope(&self, root: &Path) -> SyncScope {
        let roms_root = self.settings().library.roms_root;
        scope_for(root, roms_root.as_deref().map(Path::new))
    }

    /// The sync, the Emulation folder and what is left out of it, as this PC has them now. Refuses (SyncRefused) when
    /// this host does not sync with `ctx` right now.
    pub(super) fn emulation_guard(
        self: &Arc<Self>,
        ctx: &RequestContext,
    ) -> anyhow::Result<(&EmulationSync, PathBuf, SyncScope)> {
        self.touch_client(ctx);
        let refuse = |status: u16, code: &str| Err(SyncRefused::new(status, code, None).into());
        let (Some(sync), Some(root)) = (&self.emulation_sync, self.emulation_root()) else {
            return refuse(404, "not-found");
        };
        if self.is_my_host(ctx) {
            return refuse(404, "not-found");
        }
        if !self.settings().streaming.sync_emulation {
            return refuse(403, "sync-off");
        }
        // Not while a game runs here (played here or streamed to a client): its saves are being written.
        let running = self.deps.launcher.running().is_some();
        let (streaming, holds) = {
            let st = self.state();
            (st.host.streaming.is_some(), st.emu_holds)
        };
        // The Emulation folder is being moved.
        if running || streaming || holds > 0 {
            return refuse(409, "busy");
        }
        let scope = self.emulation_scope(&root);
        Ok((sync, root, scope))
    }

    // --- the stream a client runs on this PC --------------------------------------------------------------------------

    pub(super) fn clear_streaming(self: &Arc<Self>) {
        {
            let mut st = self.state();
            st.streaming_client_id = None;
            if st.host.streaming.take().is_none() {
                return;
            }
        }
        self.emit_status();
    }

    async fn on_run(self: &Arc<Self>) -> StreamLaunchRunResult {
        let armed = self.state().armed.take();
        let Some(a) = armed.filter(|a| a.expires_at >= self.now()) else {
            return StreamLaunchRunResult::Error {
                error: tr!("mainStreaming.host.nothingToStart"),
            };
        };
        match self.start_armed(&a).await {
            Ok(game_id) => StreamLaunchRunResult::Started { game_id },
            Err(text) => {
                // Kept for the client: all it sees of a failure here is Moonlight closing.
                // The first line is the reason; the rest (e.g. every folder searched for an emulator) is for the host's
                // log.
                let first = js_trim(text.split('\n').next().unwrap_or_default());
                let reason = if first.is_empty() { &text } else { first };
                let at = self.now();
                self.state().launch_errors.insert(
                    a.client_id.clone(),
                    ClientLaunchError {
                        game_id: a.game_id.clone(),
                        message: reason.to_string(),
                        at,
                    },
                );
                self.log.warn(format!(
                    "stream of {} for {} could not start: {text}",
                    a.game_id, a.client_name
                ));
                StreamLaunchRunResult::Error { error: text }
            }
        }
    }

    /// Start the armed game (or join the one already running): its id here, or why not.
    async fn start_armed(self: &Arc<Self>, a: &Armed) -> Result<String, String> {
        let game = self
            .offered_game(&a.game_id)
            .ok_or_else(|| tr!("mainStreaming.host.gameGone"))?;
        match self.deps.launcher.running() {
            Some(running) if running.game_id != game.id => {
                return Err(tr!("mainStreaming.host.otherGameRunning"));
            }
            Some(_) => {}
            // A card kept for its recompilation, or a recompilation's own card, starts the recompilation (there is no
            // ROM for an emulator).
            None if game.rom_removed.is_some() || plays_only_recomp(&game) => {
                self.kept_launch(&game).await?;
            }
            None => {
                let options = LaunchOptions {
                    streamed: Some(true),
                    ..Default::default()
                };
                let result = self.deps.launcher.launch(&game, Some(options)).await;
                if !result.ok {
                    return Err(match result.error {
                        Some(error) => error.message,
                        None => tr!("mainStreaming.host.gameCouldNotStart"),
                    });
                }
            }
        }
        {
            let mut st = self.state();
            st.streaming_client_id = Some(a.client_id.clone());
            st.host.streaming = Some(StreamingHostStatusStreaming {
                client_name: a.client_name.clone(),
                game_id: game.id.clone(),
                title: display_title(&game).to_string(),
            });
        }
        self.emit_status();
        Ok(game.id)
    }

    // --- hosting on and off -------------------------------------------------------------------------------------------

    /// Apply Settings > Streaming's host switch and port; the answer settles when that change is done.
    pub(super) fn apply_host_setting(self: &Arc<Self>) -> SharedDone {
        let s = self.settings().streaming;
        let (want, gen, previous) = {
            let mut st = self.state();
            if !st.started || st.disposed {
                return st.host_task.clone();
            }
            let want = AppliedHost {
                enabled: s.host_enabled && !st.suspended,
                port: s.host_port,
            };
            if want.enabled == st.applied.enabled && (!want.enabled || want.port == st.applied.port)
            {
                return st.host_task.clone();
            }
            st.applied = want;
            st.host_gen += 1;
            (want, st.host_gen, st.host_task.clone())
        };
        // Off (or asleep): close the listeners and the port forwarding now, not after a start still in progress (its
        // UPnP discovery or first Sunshine download can take minutes). That start sees `gen` changed and stops at its
        // next step.
        if !want.enabled {
            let stop = self.stop_host();
            self.spawn(stop);
        }
        // Steps of a start that was overtaken check `gen` and stop; the queue then closes whatever they opened.
        let inner = self.clone();
        let task = self.share_done(async move {
            previous.await;
            inner.stop_host().await;
            if want.enabled && !inner.stale(gen) {
                inner.start_host(want.port, gen).await;
            }
        });
        let mut st = self.state();
        // A change made meanwhile (on another thread) queued itself behind the one before: the newest stays the last.
        if st.host_gen == gen {
            st.host_task = task.clone();
        }
        task
    }

    /// A start of hosting that was overtaken (or PlayOut quits): it stops at its next step.
    fn stale(&self, gen: u64) -> bool {
        let st = self.state();
        gen != st.host_gen || st.disposed
    }

    async fn start_host(self: &Arc<Self>, port: i64, gen: u64) {
        {
            let mut st = self.state();
            st.host.state = StreamingHostStatusState::Starting;
            st.host.error = None;
        }
        self.emit_status();
        self.log.info(format!("host: starting on port {port}"));

        let certificate = (self.io.certificate)(self.deps.data_dir.join("host")).await;
        if self.stale(gen) {
            return;
        }
        let certificate = match certificate {
            Ok(certificate) => certificate,
            Err(err) => {
                return self
                    .fail_host(tr!("mainStreaming.host.certificate", "error" => message(&err)));
            }
        };
        self.state().certificate = Some(certificate.clone());
        // The settings keep it within 1..65535.
        let listen_port = u16::try_from(port).unwrap_or_default();
        let weak = Arc::downgrade(self);
        let srv = (self.io.create_host_server)(HostServerDeps {
            tls: HostServerDepsTls {
                key: certificate.key.clone(),
                cert: certificate.cert.clone(),
            },
            port: listen_port,
            host: Some("0.0.0.0".to_string()),
            log: self.log.clone(),
            auth: Arc::new({
                let weak = weak.clone();
                move |token: &str| weak.upgrade()?.auth(token)
            }),
            handlers: Arc::new(Handlers(weak.clone())),
            now: None,
        });
        let listening = srv.listen().await;
        if self.stale(gen) {
            return srv.close().await;
        }
        if let Err(err) = listening {
            return self.fail_host(if error_code_of(&err) == Some("EADDRINUSE") {
                tr!("mainStreaming.host.portInUse", "port" => port)
            } else {
                tr!("mainStreaming.host.couldNotStart", "error" => message(&err))
            });
        }
        self.state().server = Some(srv);

        let mut problems: Vec<String> = Vec::new();
        // In parallel with the rest: the admin prompt (when the rules are missing) must not hold up Sunshine or the
        // start.
        let firewall: Shared<BoxFuture<'static, FirewallResult>> = match self.deps.firewall.clone()
        {
            Some(firewall) => {
                let task = spawn_awaited(async move {
                    firewall
                        .ensure(port, port + 1)
                        .await
                        .unwrap_or(FirewallResult::Unknown)
                });
                async move { task.await.unwrap_or(FirewallResult::Unknown) }
                    .boxed()
                    .shared()
            }
            None => futures::future::ready(FirewallResult::Ok).boxed().shared(),
        };
        let resp = (self.io.create_discovery_responder)(DiscoveryResponderDeps {
            port: listen_port.wrapping_add(1),
            info: Arc::new({
                let weak = weak.clone();
                move || {
                    let inner = weak.upgrade();
                    let st = inner.as_ref().map(|inner| inner.state());
                    DiscoveryInfo {
                        id: st
                            .as_ref()
                            .map(|st| st.identity.clone())
                            .unwrap_or_default(),
                        name: inner
                            .as_ref()
                            .map(|inner| inner.host_name.clone())
                            .unwrap_or_default(),
                        port: st
                            .as_ref()
                            .and_then(|st| st.server.as_ref().map(|s| s.port()))
                            .unwrap_or(listen_port),
                        fingerprint: st
                            .as_ref()
                            .and_then(|st| st.certificate.as_ref().map(|c| c.fingerprint.clone()))
                            .unwrap_or_default(),
                    }
                }
            }),
            log: Some(self.log.clone()),
            create_socket: None,
            now: None,
        });
        match resp.start().await {
            Ok(()) => {
                if self.stale(gen) {
                    return resp.stop().await;
                }
                self.state().responder = Some(resp);
            }
            Err(err) => problems.push(tr!(
                "mainStreaming.host.discovery",
                "port" => port + 1,
                "error" => message(&err)
            )),
        }

        match self.start_launch_pipe().await {
            Ok(pipe) => {
                if self.stale(gen) {
                    return pipe.close().await;
                }
                self.state().pipe = Some(pipe);
            }
            Err(err) => {
                problems.push(tr!("mainStreaming.host.launchPipe", "error" => message(&err)));
            }
        }

        if self.stale(gen) {
            return;
        }
        self.state().host.port_forwarding =
            port_forwarding(StreamingHostStatusPortForwardingState::Checking);
        self.emit_status();
        let mapped = self.map_port(listen_port, gen).await;
        if self.stale(gen) {
            return;
        }
        // No router mapping: this PC's internet address is still looked up, so clients paired at home learn where to
        // find it from outside (it works once the user forwards the port on the router by hand). Not behind a second
        // router or the provider's shared address: nothing would get in.
        let look_up = !mapped && {
            let st = self.state();
            let pf = &st.host.port_forwarding;
            pf.state == StreamingHostStatusPortForwardingState::Unavailable
                && pf.error.as_deref() != Some(double_nat_text().as_str())
        };
        if look_up {
            let ip = (self.io.public_ip)().await;
            if self.stale(gen) {
                return;
            }
            if let Some(ip) = ip.filter(|ip| !ip.is_empty() && !is_lan_address(ip)) {
                self.state().host.port_forwarding.external_ip = Some(ip);
            }
        }
        self.emit_status();

        // Sunshine last: its download can take a while, and pairing and ROM downloads already work without it.
        match self.start_sunshine(gen).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => problems.push(format!("Sunshine: {}.", message(&err))),
        }
        let controller_driver = self.sunshine.controller_driver_installed().await;
        self.state().host.controller_driver = controller_driver;
        if self.stale(gen) {
            return;
        }
        // The admin prompt (up to 30 min unanswered) never holds this start or the next one: its result is added later.
        tokio::task::yield_now().await;
        let settled = firewall.clone().now_or_never();
        self.finish_start(&problems, settled, port);
        if settled.is_none() {
            let inner = self.clone();
            self.spawn(async move {
                let result = firewall.await;
                if !inner.stale(gen) && firewall_problem(result, port).is_some() {
                    inner.finish_start(&problems, Some(result), port);
                }
            });
        }
    }

    fn finish_start(
        self: &Arc<Self>,
        problems: &[String],
        firewall: Option<FirewallResult>,
        port: i64,
    ) {
        let blocked = firewall.and_then(|result| firewall_problem(result, port));
        let all: Vec<String> = problems.iter().cloned().chain(blocked).collect();
        let line = {
            let mut st = self.state();
            st.host.state = if all.is_empty() {
                StreamingHostStatusState::Ready
            } else {
                StreamingHostStatusState::Error
            };
            st.host.error = (!all.is_empty()).then(|| all.join(" "));
            let error = st.host.error.as_ref().map(|e| format!(" ({e})"));
            format!(
                "host: {}{}",
                st.host.state.as_str(),
                error.unwrap_or_default()
            )
        };
        self.log.info(line);
        self.emit_status();
    }

    /// The named pipe Sunshine's app talks to, listening.
    async fn start_launch_pipe(self: &Arc<Self>) -> anyhow::Result<Arc<dyn StreamLaunchServer>> {
        let token = (self.io.ensure_launch_token)(self.deps.launch_token_file.clone()).await?;
        let weak = Arc::downgrade(self);
        let on_run: OnRunFn = Arc::new({
            let weak = weak.clone();
            move || {
                let weak = weak.clone();
                async move {
                    match weak.upgrade() {
                        Some(inner) => inner.on_run().await,
                        None => StreamLaunchRunResult::Error {
                            error: tr!("mainStreaming.host.nothingToStart"),
                        },
                    }
                }
                .boxed()
            }
        });
        let wait_ended: WaitEndedFn = Arc::new({
            let (weak, waiter) = (weak.clone(), self.waiter.clone());
            move |game_id: &str, signal: CancellationToken| {
                let (weak, ended) = (weak.clone(), waiter(game_id, signal));
                async move {
                    let result = ended.await;
                    if let Some(inner) = weak.upgrade() {
                        inner.clear_streaming();
                    }
                    result
                }
                .boxed()
            }
        });
        let on_client_gone: OnClientGoneFn = Arc::new({
            move |game_id: &str| {
                let (weak, game_id) = (weak.clone(), game_id.to_string());
                async move {
                    if let Some(inner) = weak.upgrade() {
                        inner.deps.launcher.stop(&game_id).await;
                        inner.clear_streaming();
                    }
                    Ok(())
                }
                .boxed()
            }
        });
        let pipe = (self.io.create_stream_launch_server)(StreamLaunchServerDeps {
            pipe_name: self.deps.pipe_name.clone(),
            token,
            on_run,
            wait_ended,
            on_client_gone,
            log: self.log.clone(),
            request_timeout_ms: None,
        });
        pipe.listen().await?;
        Ok(pipe)
    }

    /// Install, set up and start Sunshine; false when hosting went off meanwhile.
    async fn start_sunshine(&self, gen: u64) -> anyhow::Result<bool> {
        let sunshine = &self.sunshine;
        sunshine.ensure_installed(None).await?;
        if self.stale(gen) {
            return Ok(false);
        }
        // Sunshine's own UPnP stays off (a force-ended Sunshine never deletes its mappings): map_port forwarded its
        // ports.
        sunshine
            .configure(&SunshineConfig {
                name: format!("PlayOut {}", self.host_name),
                port: None,
                app_command: self.deps.app_command.clone(),
            })
            .await?;
        sunshine.ensure_credentials().await?;
        if self.stale(gen) {
            return Ok(false);
        }
        sunshine.start().await?;
        if self.stale(gen) {
            sunshine.stop().await;
            return Ok(false);
        }
        self.revoke_sunshine_pairings().await;
        Ok(true)
    }

    fn fail_host(self: &Arc<Self>, text: String) {
        self.log.warn(format!("host: {text}"));
        {
            let mut st = self.state();
            st.host.state = StreamingHostStatusState::Error;
            st.host.error = Some(text);
        }
        self.emit_status();
    }

    fn no_forwarding(&self, error: Option<String>) -> bool {
        self.state().host.port_forwarding = StreamingHostStatusPortForwarding {
            state: StreamingHostStatusPortForwardingState::Unavailable,
            external_ip: None,
            error,
        };
        false
    }

    /// Map one port (fails when the router refuses): `Stale` when hosting went off meanwhile (the mapping is gone
    /// again), else the lease the router granted (0: a permanent mapping).
    async fn add_mapping(
        &self,
        gateway: &UpnpGateway,
        request: PortMappingRequest,
        gen: u64,
    ) -> anyhow::Result<(Mapped, u32)> {
        let (protocol, external_port) = (request.protocol, request.external_port);
        let lease_seconds = gateway
            .actions
            .add_port_mapping(request)
            .await?
            .lease_seconds;
        let kept = {
            let mut st = self.state();
            let kept = gen == st.host_gen && !st.disposed;
            if kept {
                st.gateway = Some(gateway.clone());
                st.mappings.push(RouterMapping {
                    protocol,
                    external_port,
                    permanent: lease_seconds == 0,
                });
            }
            kept
        };
        if !kept {
            // Turned off or quitting while the router answered: nothing may stay forwarded, nor be recorded as ours.
            let _ = gateway
                .actions
                .delete_port_mapping(DeletePortMappingRequest {
                    protocol,
                    external_port,
                })
                .await;
            return Ok((Mapped::Stale, lease_seconds));
        }
        if lease_seconds == 0 {
            self.store()
                .update(Box::new(move |d| {
                    d.permanent_mappings.push(StoredMapping {
                        protocol,
                        external_port: external_port as u16,
                    });
                }))
                .await?;
        }
        Ok((Mapped::Yes, lease_seconds))
    }

    /// UPnP: forward the host port, so clients can come in over the internet. True when it is mapped.
    async fn map_port(self: &Arc<Self>, port: u16, gen: u64) -> bool {
        let found = self.io.upnp.discover(None).await;
        if self.stale(gen) {
            return false;
        }
        let Some(gateway) = found else {
            return self.no_forwarding(None);
        };
        // Mappings an earlier run could only make permanent: gone first, so none piles up on the router.
        let leftovers = self.store().get().permanent_mappings;
        if !leftovers.is_empty() {
            for m in leftovers {
                let _ = gateway
                    .actions
                    .delete_port_mapping(DeletePortMappingRequest {
                        protocol: m.protocol,
                        external_port: u32::from(m.external_port),
                    })
                    .await;
            }
            let cleared = self
                .store()
                .update(Box::new(|d| d.permanent_mappings.clear()))
                .await;
            if let Err(err) = cleared {
                self.log.warn(format!("UPnP: {}", message(&err)));
            }
        }
        let Some(internal_client) = (self.io.internal_client)(&gateway.host) else {
            return self.no_forwarding(Some(tr!("mainStreaming.router.noAddress")));
        };
        let request = |protocol: PortProtocol, p: u32, description: &str| PortMappingRequest {
            protocol,
            external_port: p,
            internal_port: p,
            internal_client: internal_client.clone(),
            description: description.to_string(),
            lease_seconds: LEASE_SECONDS,
        };
        let mut leased: Vec<PortMappingRequest> = Vec::new();
        // The shortest lease the router granted (NAT-PMP routers may grant less than asked): renewed at half of it.
        let mut shortest_lease = u32::MAX;
        let own = request(PortProtocol::Tcp, u32::from(port), "PlayOut host");
        match self.add_mapping(&gateway, own.clone(), gen).await {
            Ok((Mapped::Stale, _)) => return false,
            Ok((Mapped::Yes, 0)) => {}
            Ok((Mapped::Yes, lease)) => {
                shortest_lease = shortest_lease.min(lease);
                leased.push(own);
            }
            Err(err) => {
                self.log
                    .warn(format!("UPnP port mapping failed: {}", message(&err)));
                return self.no_forwarding(Some(tr!("mainStreaming.router.refused")));
            }
        }
        // Sunshine's GameStream ports, which its own UPnP would map but never delete when it is ended by force.
        let mut stream_ports_missing = 0;
        for (protocol, p) in sunshine_ports(SUNSHINE_DEFAULT_PORT) {
            let p = u32::try_from(p).unwrap_or_default();
            let req = request(protocol, p, "PlayOut streaming");
            match self.add_mapping(&gateway, req.clone(), gen).await {
                Ok((Mapped::Stale, _)) => return false,
                Ok((Mapped::Yes, 0)) => {}
                Ok((Mapped::Yes, lease)) => {
                    shortest_lease = shortest_lease.min(lease);
                    leased.push(req);
                }
                Err(err) => {
                    stream_ports_missing += 1;
                    self.log.warn(format!(
                        "UPnP: {} {p} for Sunshine not forwarded: {}",
                        match protocol {
                            PortProtocol::Tcp => "TCP",
                            PortProtocol::Udp => "UDP",
                        },
                        message(&err)
                    ));
                }
            }
        }
        // A stop that came in meanwhile released what was mapped: a renew timer now would map it again.
        if self.stale(gen) {
            return false;
        }
        if !leased.is_empty() {
            let every = RENEW_MS.min(u64::from(shortest_lease.max(60)) * 500);
            let (gateway, log) = (gateway.clone(), self.log.clone());
            let timer = tokio::spawn(async move {
                loop {
                    sleep_ms(every).await;
                    for req in &leased {
                        let renewed = gateway.actions.add_port_mapping(req.clone());
                        if let Err(err) = crate::main_process::caught(renewed).await {
                            log.warn(format!("UPnP renew: {}", message(&err)));
                        }
                    }
                }
            });
            let mut st = self.state();
            if gen == st.host_gen && !st.disposed {
                set_timer(&mut st.renew_timer, Some(timer));
            } else {
                timer.abort();
                return false;
            }
        }
        let external_ip = match gateway.actions.external_ip().await {
            Ok(ip) => Some(ip).filter(|ip| !ip.is_empty()),
            Err(err) => {
                self.log
                    .warn(format!("UPnP external address: {}", message(&err)));
                None
            }
        };
        if self.stale(gen) {
            return false;
        }
        // The router's own "internet" address is private or shared (CGNAT, 100.64/10): another router or the provider
        // sits in front of it, and nothing from the internet gets in however much this router forwards.
        if let Some(ip) = external_ip.as_deref().filter(|ip| is_lan_address(ip)) {
            self.log.warn(format!(
                "UPnP: the router's internet address {ip} is not public (double NAT or CGNAT)"
            ));
            self.release_mapping().await;
            return self.no_forwarding(Some(double_nat_text()));
        }
        self.state().host.port_forwarding = StreamingHostStatusPortForwarding {
            state: StreamingHostStatusPortForwardingState::Mapped,
            external_ip: external_ip.clone(),
            error: (stream_ports_missing > 0).then(stream_ports_text),
        };
        let shown = external_ip.map(|ip| format!(" (internet address {ip})"));
        self.log.info(format!(
            "UPnP: port {port} forwarded{}",
            shown.unwrap_or_default()
        ));
        true
    }

    /// Delete the router mappings hosting made. What was mapped is forgotten at the call, not at the first poll.
    pub(super) fn release_mapping(self: &Arc<Self>) -> BoxFuture<'static, ()> {
        let (gateway, list) = {
            let mut st = self.state();
            set_timer(&mut st.renew_timer, None);
            (st.gateway.take(), std::mem::take(&mut st.mappings))
        };
        let Some(gateway) = gateway.filter(|_| !list.is_empty()) else {
            return futures::future::ready(()).boxed();
        };
        let inner = self.clone();
        async move {
            let results = join_all(list.into_iter().map(|m| {
                let gateway = gateway.clone();
                async move {
                    let deleted = gateway
                        .actions
                        .delete_port_mapping(DeletePortMappingRequest {
                            protocol: m.protocol,
                            external_port: m.external_port,
                        });
                    with_timeout(
                        deleted,
                        MAPPING_DELETE_WAIT_MS,
                        "removing the port forwarding",
                    )
                    .await
                    .map(|_| m)
                }
            }))
            .await;
            let mut removed: Vec<RouterMapping> = Vec::new();
            for result in results {
                match result {
                    Ok(m) if m.permanent => removed.push(m),
                    Ok(_) => {}
                    Err(err) => inner.log.warn(format!("UPnP: {}", message(&err))),
                }
            }
            if removed.is_empty() {
                return;
            }
            let saved = inner
                .store()
                .update(Box::new(move |d| {
                    d.permanent_mappings.retain(|x| {
                        !removed.iter().any(|m| {
                            m.protocol == x.protocol
                                && m.external_port == u32::from(x.external_port)
                        })
                    });
                }))
                .await;
            if let Err(err) = saved {
                inner.log.warn(format!("UPnP: {}", message(&err)));
            }
        }
        .boxed()
    }

    /// Hosting off: what was open is taken at the call (as the original did before its first await), so nothing uses it
    /// meanwhile; the answer settles once it is closed.
    pub(super) fn stop_host(self: &Arc<Self>) -> BoxFuture<'static, ()> {
        self.pairing.cancel();
        let (server, responder, pipe) = {
            let mut st = self.state();
            set_timer(&mut st.pin_timer, None);
            st.armed = None;
            (st.server.take(), st.responder.take(), st.pipe.take())
        };
        let release = self.release_mapping();
        let inner = self.clone();
        async move {
            let close_server = async {
                if let Some(s) = &server {
                    s.close().await;
                }
            };
            let close_responder = async {
                if let Some(r) = &responder {
                    r.stop().await;
                }
            };
            let close_pipe = async {
                if let Some(p) = &pipe {
                    p.close().await;
                }
            };
            tokio::join!(
                close_server,
                close_responder,
                close_pipe,
                inner.sunshine.stop(),
                release
            );
            if server.is_some() {
                inner.log.info("host: stopped");
            }
            {
                let mut st = inner.state();
                st.host.state = StreamingHostStatusState::Off;
                st.host.error = None;
                st.host.port_forwarding =
                    port_forwarding(StreamingHostStatusPortForwardingState::Off);
                st.host.streaming = None;
                st.streaming_client_id = None;
            }
            inner.emit_status();
        }
        .boxed()
    }
}
