//! What the rest of PlayOut calls on the streaming service.

use super::sync::Exchange;
use super::*;

impl Inner {
    /// Undone by dispose() (at once when that was already called).
    pub(super) fn keep(&self, off: Unsubscribe) {
        {
            let mut st = self.state();
            if !st.disposed {
                st.offs.push(off);
                return;
            }
        }
        off();
    }

    /// Calls `changed` with the switch's new value whenever the user turns that switch of Settings > Streaming on or
    /// off.
    fn on_switch(
        self: &Arc<Self>,
        read: fn(&Settings) -> bool,
        changed: impl Fn(&Arc<Inner>, bool) + Send + Sync + 'static,
    ) {
        let was_on = AtomicBool::new(read(&self.settings()));
        let weak = Arc::downgrade(self);
        self.keep(
            self.deps
                .settings
                .on_change(Arc::new(move |next: &Settings| {
                    let on = read(next);
                    if was_on.swap(on, Ordering::SeqCst) == on {
                        return;
                    }
                    if let Some(inner) = weak.upgrade() {
                        changed(&inner, on);
                    }
                })),
        );
    }

    fn on_event(
        self: &Arc<Self>,
        event: PlayOutEventName,
        then: impl Fn(&Arc<Inner>) + Send + Sync + 'static,
    ) {
        let weak = Arc::downgrade(self);
        self.keep(self.deps.events.on(event, move |_| {
            if let Some(inner) = weak.upgrade() {
                then(&inner);
            }
        }));
    }

    /// The tools' versions for Settings, without starting either.
    async fn read_tool_versions(&self) {
        let installed = |name: &str| read_installed_tool(self.deps.data_dir.join(name).join("app"));
        let (sunshine, moonlight) = (installed("sunshine").await, installed("moonlight").await);
        let mut st = self.state();
        let st = &mut *st;
        for (installed, status) in [
            (sunshine, &mut st.sunshine_status),
            (moonlight, &mut st.moonlight_status),
        ] {
            if let Some(installed) =
                installed.filter(|_| status.state == StreamingToolStatusState::Missing)
            {
                *status = StreamingToolStatus {
                    version: Some(installed.tag),
                    ..tool_status(StreamingToolStatusState::Installed)
                };
            }
        }
    }

    /// A library change can turn a host-only game into this PC's own (a ROM just downloaded): no request needed. So can
    /// the recompilation catalogs loading or changing (host-only games' recompilations are matched here).
    fn rebuild_soon(self: &Arc<Self>) {
        let timer = self.after(500, |inner| {
            inner.state().rebuild_timer = None;
            if !inner.state().disposed {
                inner.rebuild();
            }
        });
        set_timer(&mut self.state().rebuild_timer, timer);
    }

    /// The regular refresh of the hosts' games, every REFRESH_MS.
    fn start_refresh_timer(self: &Arc<Self>) {
        let mut st = self.state();
        if st.refresh_timer.is_some() || st.disposed {
            return;
        }
        let weak = Arc::downgrade(self);
        st.refresh_timer = self.spawn_task(async move {
            loop {
                sleep_ms(REFRESH_MS).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.refresh_remote(false);
            }
        });
    }

    async fn start(self: &Arc<Self>) {
        self.ready().await;
        {
            let mut st = self.state();
            if st.started || st.disposed {
                return;
            }
            st.started = true;
        }
        self.read_tool_versions().await;
        let disposed = || self.state().disposed;

        let host_was_on = AtomicBool::new(self.settings().streaming.host_enabled);
        let weak = Arc::downgrade(self);
        self.keep(
            self.deps
                .settings
                .on_change(Arc::new(move |next: &Settings| {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    // Hosting switched on by the user: a declined firewall prompt is asked again.
                    let on = next.streaming.host_enabled;
                    let turned_on = !host_was_on.swap(on, Ordering::SeqCst) && on;
                    match inner.deps.firewall.clone().filter(|_| turned_on) {
                        Some(firewall) => {
                            let task = inner.clone();
                            inner.spawn(async move {
                                let _ = firewall.forget_declined().await;
                                task.apply_host_setting();
                            });
                        }
                        None => {
                            inner.apply_host_setting();
                        }
                    }
                })),
        );
        // The Library tabs sync: this PC's copy is read before the first refresh; a change here goes to the hosts 2 s
        // later; the switch turned on sends it at once.
        if let Some(tabs_sync) = &self.tabs_sync {
            tabs_sync.load().await;
            if disposed() {
                return;
            }
            self.state().tabs_loaded = true;
            let weak = Arc::downgrade(self);
            let after = self
                .deps
                .library_tabs
                .as_ref()
                .and_then(|t| t.after_change_ms)
                .unwrap_or(TABS_AFTER_CHANGE_MS);
            self.keep(tabs_sync.on_local_change(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.exchange_soon(Exchange::Tabs, after);
                }
            }));
            self.on_switch(
                |s| s.streaming.sync_library_tabs,
                |inner, on| {
                    if on {
                        inner.exchange_soon(Exchange::Tabs, 0);
                    }
                },
            );
            let tabs_sync = tabs_sync.clone();
            self.keep(Box::new(move || tabs_sync.dispose()));
        }
        // The favourites sync: a change here goes to the hosts 2 s later; the switch turned on sends at once (and the
        // host-only games show or drop their hosts' favourites).
        let weak = Arc::downgrade(self);
        let after = self
            .deps
            .favorites_after_change_ms
            .unwrap_or(FAVORITES_AFTER_CHANGE_MS);
        self.keep(
            self.deps
                .library
                .on_user_favorite(Arc::new(move |_id: &str| {
                    if let Some(inner) = weak.upgrade() {
                        inner.exchange_soon(Exchange::Favorites, after);
                    }
                })),
        );
        self.on_switch(
            |s| s.streaming.sync_favorites,
            |inner, on| {
                inner.rebuild();
                if on {
                    inner.exchange_soon(Exchange::Favorites, 0);
                }
            },
        );
        // The play time sync: its cursors are read before the first refresh; a game ending here sends its session soon
        // after.
        self.recency_relay.load().await;
        if disposed() {
            return;
        }
        if let Some(playtime_state) = &self.playtime_state {
            playtime_state.load().await;
            if disposed() {
                return;
            }
            self.state().playtime_loaded = true;
            self.on_event(PlayOutEventName::SessionEnded, |inner| {
                inner.exchange_soon(Exchange::Playtime, inner.playtime_after_game_ms());
            });
        }
        // The switch: turned on exchanges at once; either way the host-only games show or drop when their hosts last
        // played them.
        self.on_switch(
            |s| s.streaming.sync_playtime,
            |inner, on| {
                inner.rebuild();
                if on {
                    inner.exchange_soon(Exchange::Playtime, 0);
                }
            },
        );
        self.on_switch(
            |s| s.streaming.sync_emulation,
            |inner, on| {
                if on {
                    inner.sync_emulation();
                } else {
                    inner.abort_emulation_sync();
                    inner.state().emu_status.clear();
                    inner.emit_status();
                }
            },
        );
        // A game starting on this PC stops a pass (its saves are about to change); one ending brings a pass soon after.
        self.on_event(PlayOutEventName::SessionStarted, |inner| {
            inner.abort_emulation_sync();
        });
        self.on_event(PlayOutEventName::SessionEnded, |inner| {
            inner.sync_emulation_soon(EMULATION_AFTER_GAME_MS);
        });
        self.on_event(PlayOutEventName::LibraryChanged, Inner::rebuild_soon);
        self.on_event(PlayOutEventName::RecompChanged, Inner::rebuild_soon);
        // A saved edit of a host-only game (or the cloud) shows at once.
        let weak = Arc::downgrade(self);
        self.keep(self.deps.library.on_remote_view_change(Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                if !inner.state().disposed {
                    inner.rebuild();
                }
            }
        })));
        self.start_refresh_timer();
        self.apply_host_setting();
        // The hosts' last games at once (from disk), then what they offer now.
        self.load_saved_offers().await;
        self.rebuild();
        self.offers_loaded.cancel();
        self.refresh_remote(false);
        self.emit_status();
    }

    async fn find_hosts(self: &Arc<Self>) -> anyhow::Result<Vec<DiscoveredHost>> {
        self.ready().await;
        let found = self.discover(None).await;
        if !self.learn_addresses(&found).await?.is_empty() {
            self.emit_status();
        }
        let hosts = self.store().get().hosts;
        let identity = self.state().identity.clone();
        Ok(found
            .into_iter()
            .filter(|f| f.id != identity)
            .map(|f| DiscoveredHost {
                paired: hosts.iter().any(|h| h.id == f.id),
                id: f.id,
                name: f.name,
                address: f.address,
                port: i64::from(f.port),
            })
            .collect())
    }

    /// The first start's look for hosts (first_start_hosts), made once.
    async fn look_for_first_hosts(self: &Arc<Self>) -> Vec<DiscoveredHost> {
        if self.deps.first_start != Some(true) {
            return Vec::new();
        }
        self.ready().await;
        if !self.store().get().hosts.is_empty() {
            return Vec::new();
        }
        let mut hosts = match self.find_hosts().await {
            Ok(found) => found,
            Err(err) => {
                self.log.warn(format!(
                    "looking for hosts at first start: {}",
                    message(&err)
                ));
                Vec::new()
            }
        };
        hosts.retain(|h| !h.paired);
        if !hosts.is_empty() {
            self.log.info(format!(
                "first start: {} PlayOut host(s) on the network",
                hosts.len()
            ));
        }
        hosts
    }

    async fn scan_host(self: &Arc<Self>, h: &StoredHost) -> anyhow::Result<()> {
        let (conn, _) = self.reach(h).await?;
        conn.scan().await?;
        let until = self.now() + HOST_SCAN_WAIT_MS;
        while self.now() < until && !self.state().disposed {
            (self.io.sleep)(2000).await;
            if !conn.scan_running().await.unwrap_or(false) {
                break;
            }
        }
        Ok(())
    }

    /// The host was just paired: its games directly, for a refresh already running read the host list before this host
    /// was in it.
    fn first_offer(self: &Arc<Self>, h: &StoredHost) {
        let (inner, h) = (self.clone(), h.clone());
        self.spawn(async move {
            let ok = inner.fetch_offer(&h).await;
            if inner.state().disposed {
                return;
            }
            inner.rebuild();
            inner.emit_status();
            if !ok {
                return;
            }
            inner.sync_from_hosts();
            inner.fetch_missing_updates();
            // The Emulation folder at once (BIOS, saves, ...: everything but roms, Updates and DLC and texturepacks),
            // not at the next refresh: on a new PC its first pass downloads the host's folder.
            inner.sync_emulation();
        });
    }

    async fn pair_host(self: &Arc<Self>, input: &str, pin: &str) -> anyhow::Result<PairedHost> {
        self.ready().await;
        let target = parse_host_address(input, self.settings().streaming.host_port)?;
        let address = target.address.as_str();
        let identity = self.state().identity.clone();
        let paired = self
            .io
            .host_client
            .pair(address, target.port, pin, &identity, &self.host_name)
            .await;
        let res = paired.map_err(|err| anyhow!(self.pair_error_text(&err, address)))?;
        if !HOST_ID.is_match(&res.host_id) {
            return Err(anyhow!(tr!("mainStreaming.add.unusableId")));
        }
        if res.host_id == identity {
            return Err(anyhow!(tr!("mainStreaming.add.thisPc")));
        }
        let host_name = if res.host_name.is_empty() {
            address
        } else {
            res.host_name.as_str()
        };
        // That computer is this PC's client: it may not become this PC's host too (the library goes one way only).
        if self.is_my_client(&res.host_id) {
            let conn = self.io.host_client.connect(ConnectOptions {
                address: address.to_string(),
                port: target.port,
                fingerprint: res.fingerprint.clone(),
                token: res.token.clone(),
            });
            let _ = conn.unpair().await;
            return Err(anyhow!(
                tr!("mainStreaming.add.isClient", "name" => host_name)
            ));
        }
        let lan = is_lan_address(address);
        let existing = self.stored_host(&res.host_id);
        let (known_lan, known_wan) =
            existing.map_or((None, None), |h| (h.lan_address, h.wan_address));
        let at = iso(self.now());
        let typed = Some(address.to_string());
        let record = StoredHost {
            id: res.host_id.clone(),
            name: js_slice(host_name, 128),
            fingerprint: res.fingerprint.to_lowercase(),
            token: res.token.clone(),
            // The address that worked goes where it belongs; a typed internet name beats the router's current IP.
            lan_address: if lan { typed.clone() } else { known_lan },
            wan_address: if lan {
                res.external_ip.clone().or(known_wan)
            } else {
                typed.clone()
            },
            port: target.port,
            paired_at: at.clone(),
            last_seen: Some(at),
        };
        let saved = record.clone();
        self.store()
            .update(Box::new(move |d| {
                d.hosts.retain(|h| h.id != saved.id);
                d.hosts.push(saved);
            }))
            .await?;
        {
            let rt = self.runtime(&record.id);
            let mut rt = rt.lock();
            rt.preferred = typed;
            rt.online = true;
            rt.error = None;
            rt.stream_error = None;
        }
        self.host_seen(&record);
        self.log.info(format!(
            "paired with {} ({})",
            record.name,
            if lan { "local network" } else { "internet" }
        ));
        self.pair_moonlight_later(&record);
        self.first_offer(&record);
        self.emit_status();
        Ok(self.paired_host(&record))
    }

    async fn set_host_address(
        self: &Arc<Self>,
        host_id: &str,
        input: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ready().await;
        let h = self
            .stored_host(host_id)
            .ok_or_else(|| anyhow!(tr!("mainStreaming.wan.notPaired")))?;
        let input = input.filter(|text| !js_trim(text).is_empty());
        let parsed = input
            .map(|text| parse_host_address(text, i64::from(h.port)))
            .transpose()?;
        if let Some(parsed) = &parsed {
            if is_lan_address(&parsed.address) {
                return Err(anyhow!(tr!("mainStreaming.wan.lanAddress")));
            }
            // One port for both addresses: the router must forward the host's own port (the same number outside).
            if parsed.port != h.port {
                return Err(anyhow!(tr!(
                    "mainStreaming.wan.portMismatch",
                    "name" => &h.name,
                    "port" => i64::from(h.port)
                )));
            }
        }
        let set = parsed.is_some();
        let id = host_id.to_string();
        self.store()
            .update(Box::new(move |d| {
                if let Some(x) = d.hosts.iter_mut().find(|y| y.id == id) {
                    x.wan_address = parsed.map(|p| p.address);
                }
            }))
            .await?;
        self.log.info(format!(
            "{}'s internet address {}",
            h.name,
            if set { "set" } else { "cleared" }
        ));
        // This host now, from the new address (a refresh already running would still use the old one).
        if let Some(updated) = self.stored_host(host_id) {
            self.fetch_offer(&updated).await;
        }
        self.rebuild();
        self.emit_status();
        Ok(())
    }

    async fn remove_host(self: &Arc<Self>, host_id: &str) -> anyhow::Result<()> {
        self.ready().await;
        let Some(h) = self.stored_host(host_id) else {
            return Ok(());
        };
        // The host forgets this PC too when it can be reached; removing here never waits on it for long (the request
        // goes on by itself).
        let unpair = self.share({
            let (inner, h) = (self.clone(), h.clone());
            async move {
                let (conn, _) = inner.reach(&h).await?;
                conn.unpair().await
            }
        });
        let unpair = async move { unpair.await.map(|_| ()).map_err(anyhow::Error::from) };
        if let Err(err) = with_timeout(unpair, UNPAIR_WAIT_MS, "unpairing").await {
            self.log
                .debug(format!("unpair on {}: {}", h.name, message(&err)));
        }
        for entry in self.queued_from(host_id) {
            self.deps.install_queue.remove(&entry.game_id);
        }
        // A pass with this host stops first, so it does not write its state back after it is forgotten.
        let ending = {
            let mut st = self.state();
            st.unreachable_hosts.remove(host_id);
            st.awaited_files.retain(|_, a| a.host_id != host_id);
            st.runtimes.remove(host_id);
            (st.emu_host_id.as_deref() == Some(host_id)).then(|| {
                if let Some(ac) = &st.emu_abort {
                    ac.cancel();
                }
                st.emu_host_done.clone()
            })
        };
        if let Some(ending) = ending {
            ending.cancelled().await;
        }
        self.state().emu_status.remove(host_id);
        if let Some(sync) = &self.emulation_sync {
            sync.forget_host(host_id).await;
        }
        let id = host_id.to_string();
        self.store()
            .update(Box::new(move |d| d.hosts.retain(|x| x.id != id)))
            .await?;
        self.drop_saved_offer(host_id).await;
        let _ = tokio::fs::remove_dir_all(self.media_cache_dir(host_id)).await;
        self.log.info(format!("removed host {}", h.name));
        self.rebuild();
        self.emit_status();
        Ok(())
    }

    async fn dispose(self: &Arc<Self>) {
        let (offs, jobs, stream) = {
            let mut st = self.state();
            set_timer(&mut st.remote_achievements_timer, None);
            if st.disposed {
                return;
            }
            st.disposed = true;
            st.host_gen += 1;
            let st = &mut *st;
            for timer in [
                &mut st.status_timer,
                &mut st.rebuild_timer,
                &mut st.pin_timer,
                &mut st.emu_timer,
                &mut st.retry_timer,
                &mut st.igdb_push_timer,
                &mut st.stream_end_timer,
                &mut st.refresh_timer,
            ] {
                set_timer(timer, None);
            }
            for pass in st.passes.values_mut() {
                set_timer(&mut pass.timer, None);
            }
            if let Some(ac) = &st.emu_abort {
                ac.cancel();
            }
            if let Some(run) = &st.updates_fetch {
                run.ac.cancel();
            }
            (
                std::mem::take(&mut st.offs),
                st.jobs.clone(),
                st.stream.clone(),
            )
        };
        for off in offs {
            off();
        }
        for job in jobs {
            job.ac.cancel();
        }
        self.offers_loaded.cancel();
        if let Some(s) = stream {
            let minimized = {
                let mut now = s.now.lock();
                now.cancelled = true;
                now.minimized
            };
            s.kill_pair_window();
            s.kill_window();
            if minimized {
                self.deps.window.restore();
            }
        }
        self.sunshine.dispose();
        let (server, responder, pipe) = {
            let mut st = self.state();
            (st.server.take(), st.responder.take(), st.pipe.take())
        };
        tokio::join!(
            async {
                if let Some(s) = &server {
                    s.close().await;
                }
            },
            async {
                if let Some(r) = &responder {
                    r.stop().await;
                }
            },
            async {
                if let Some(p) = &pipe {
                    p.close().await;
                }
            },
        );
        // What is still being written to this PC's disk, before the waits on the router below (which can use up the
        // time the app gives a quit): the play time cursors of an exchange that just ended are not lost, and no offer
        // lands in the data folder after dispose().
        if let Some(playtime_state) = &self.playtime_state {
            playtime_state.flush().await;
        }
        let offer_saves: Vec<SharedDone> = self.state().offer_saves.values().cloned().collect();
        join_all(offer_saves).await;
        if let Some(tabs_sync) = &self.tabs_sync {
            tabs_sync.flush().await;
        }
        self.recency_relay.flush().await;
        // A fetch of missing updates and DLC (stopped above) has let go of its files, and what it remembers is saved.
        let updates_run = self.state().updates_run.clone();
        if let Some(running) = updates_run {
            running.await;
        }
        let memory_save = self.state().updates_memory_save.clone();
        memory_save.await;
        // A start in progress may be waiting on the router: give it a moment, so a mapping it gets now is released below
        // (one that comes even later is deleted by map_port itself, which sees the service disposed).
        let host_task = self.state().host_task.clone();
        within(host_task, MAPPING_DELETE_WAIT_MS).await;
        self.release_mapping().await;
        if let Err(err) = self.store().flush().await {
            self.log
                .warn(format!("streaming secrets: {}", message(&err)));
        }
    }
}

impl StreamingService {
    /// The deferred start-up: hosting per the settings, the remote library, the 5-minute refresh.
    pub async fn start(&self) -> anyhow::Result<()> {
        self.inner.start().await;
        Ok(())
    }

    pub async fn status(&self) -> StreamingStatus {
        self.inner.ready().await;
        self.inner.build_status()
    }

    pub async fn start_pairing(&self) -> anyhow::Result<StreamingStatus> {
        let inner = &self.inner;
        inner.ready().await;
        if !inner.settings().streaming.host_enabled {
            return Err(anyhow!(tr!("mainStreaming.pin.hostingOff")));
        }
        if inner.state().server.is_none() {
            return Err(anyhow!(tr!("mainStreaming.pin.hostNotRunning")));
        }
        let pin = match inner.pairing.start() {
            Ok(pin) => pin,
            Err(err) => {
                inner.emit_status();
                return Err(err.into());
            }
        };
        // The PIN disappears from Settings when it expires.
        let left = u64::try_from(pin.expires_at - inner.now()).unwrap_or(0);
        let timer = inner.after(left + 50, |inner| {
            inner.state().pin_timer = None;
            inner.emit_status();
        });
        set_timer(&mut inner.state().pin_timer, timer);
        inner.log.info("pairing PIN shown");
        inner.emit_status();
        Ok(inner.build_status())
    }

    pub async fn cancel_pairing(&self) -> StreamingStatus {
        let inner = &self.inner;
        inner.ready().await;
        inner.pairing.cancel();
        set_timer(&mut inner.state().pin_timer, None);
        inner.emit_status();
        inner.build_status()
    }

    pub async fn remove_client(&self, client_id: &str) -> anyhow::Result<StreamingStatus> {
        let inner = &self.inner;
        inner.ready().await;
        inner.forget_client(client_id).await?;
        inner.log.info("a paired client was removed");
        inner.emit_status();
        Ok(inner.build_status())
    }

    pub async fn find_hosts(&self) -> anyhow::Result<Vec<DiscoveredHost>> {
        self.inner.find_hosts().await
    }

    /// PlayOut's first start on this PC (no settings file yet) with no host paired: the PlayOut hosts found on the
    /// network, for the "connect a host" prompt; none otherwise. Looked for once per run.
    pub async fn first_start_hosts(&self) -> Vec<DiscoveredHost> {
        let inner = &self.inner;
        let lookup = {
            let mut st = inner.state();
            match &st.first_start_lookup {
                Some(lookup) => lookup.clone(),
                None => {
                    let looking = inner.clone();
                    let lookup =
                        inner.share_plain(async move { looking.look_for_first_hosts().await });
                    st.first_start_lookup = Some(lookup.clone());
                    lookup
                }
            }
        };
        let hosts = lookup.await;
        // The lookup runs once; what is still worth offering is checked at every call (a host paired since is not).
        if inner.store().get().hosts.is_empty() {
            hosts
        } else {
            Vec::new()
        }
    }

    pub async fn pair_host(&self, address: &str, pin: &str) -> anyhow::Result<PairedHost> {
        self.inner.pair_host(address, pin).await
    }

    pub async fn remove_host(&self, host_id: &str) -> anyhow::Result<StreamingStatus> {
        self.inner.remove_host(host_id).await?;
        Ok(self.inner.build_status())
    }

    /// The paired host's internet address or name, as the user typed it ("203.0.113.5", "home.example.net:47900");
    /// None forgets it. Its games are fetched again from there.
    pub async fn set_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> anyhow::Result<StreamingStatus> {
        self.inner.set_host_address(host_id, address).await?;
        Ok(self.inner.build_status())
    }

    pub async fn remote_library(&self) -> RemoteLibrary {
        self.inner.ready().await;
        let remote = self.inner.state().remote.clone();
        (*remote).clone()
    }

    /// This PC's own counts of the hosts' ROMs (remote_retro) or its own Workshop answers (remote_workshop) changed: the
    /// remote library is shown again (no request).
    pub fn remote_achievements_changed(&self) {
        if self.inner.state().disposed {
            return;
        }
        let timer = self.inner.after(200, |inner| {
            let show = {
                let mut st = inner.state();
                st.remote_achievements_timer = None;
                // Before start the hosts' offers are not loaded yet: start's own rebuild shows them with these counts.
                !st.disposed && st.started
            };
            if show {
                inner.rebuild();
            }
        });
        set_timer(&mut self.inner.state().remote_achievements_timer, timer);
    }

    /// The other name callers know [`StreamingService::remote_achievements_changed`] by.
    pub fn note_remote_achievements(&self) {
        self.remote_achievements_changed();
    }

    /// This PC's IGDB login changed (the user's edit, or one taken from another PC): it is sent to every reachable host
    /// shortly (igdb_login_sync.rs). A host's own change reaches its clients at their next refresh.
    pub fn igdb_login_changed(&self) {
        self.inner.igdb_login_changed_soon();
    }

    /// A host-only game (`remote:` id) as its host offers it, before this PC's cloud and edits are laid over it (the
    /// Edit sheet's "scraped" layer); None when the remote library has no such game.
    pub async fn remote_game_base(&self, game_id: &str) -> Option<Game> {
        self.inner.ready().await;
        let st = self.inner.state();
        st.remote_base.get(game_id).cloned()
    }

    pub async fn refresh_remote_library(&self) -> RemoteLibrary {
        self.inner.ready().await;
        self.inner.refresh_remote(false).await;
        let remote = self.inner.state().remote.clone();
        (*remote).clone()
    }

    /// A client's Scan: every paired host rescans its library, then its games are fetched again (none: nothing to do).
    pub async fn scan_hosts(&self) {
        let inner = &self.inner;
        inner.ready().await;
        let mut hosts = inner.store().get().hosts;
        hosts.retain(|h| !inner.is_my_client(&h.id));
        if hosts.is_empty() {
            return;
        }
        // Each host rescans its own library (a host from before this feature just has nothing to rescan), then its
        // games are fetched again.
        join_all(hosts.iter().map(|h| async move {
            if let Err(err) = inner.scan_host(h).await {
                inner
                    .log
                    .info(format!("library scan on {}: {}", h.name, message(&err)));
            }
        }))
        .await;
        // A refresh that started before the scans ended would bring the old lists: one more, after it.
        let running = inner.state().refreshing.clone();
        if let Some(running) = running {
            running.await;
        }
        inner.refresh_remote(false).await;
    }

    pub async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> anyhow::Result<()> {
        // On its own: the stream goes on whatever becomes of the call.
        let inner = self.inner.clone();
        let (game_id, host_id) = (game_id.to_string(), host_id.map(str::to_string));
        self.inner
            .share(async move { inner.stream_game(&game_id, host_id.as_deref()).await })
            .await
            .map_err(anyhow::Error::from)
    }

    pub async fn stop_stream(&self) {
        self.inner.stop_stream().await;
    }

    /// Whether this PC streams a game from a host right now (Moonlight started, also before the session reads
    /// 'streaming'): the main window's parking treats it like a local game.
    pub fn stream_active(&self) -> bool {
        self.inner.state().stream.is_some()
    }

    /// Make a host-only game (`remote:` id) a favourite or not on its host(s) (the favourites sync), then show it. Fails
    /// while the sync is off here, or when none of its hosts takes it (unreachable, or an older PlayOut).
    pub async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> anyhow::Result<()> {
        self.inner.set_remote_favorite(game_id, favorite).await
    }

    /// A host-only game's (`remote:` id) achievements list, from the first of its hosts that has one (its Steam /
    /// RetroAchievements account). None when none has (or the game is not shown here); fails when no host that has it
    /// could be reached.
    pub async fn achievements_for(
        &self,
        game_id: &str,
    ) -> anyhow::Result<Option<AchievementsInfo>> {
        self.inner.achievements_for(game_id).await
    }

    /// Queue a host's ROM game for download (it starts at once when nothing else downloads).
    pub async fn download_remote_rom(&self, game_id: &str) -> anyhow::Result<()> {
        self.inner.ready().await;
        let target = self
            .inner
            .download_target(game_id)
            .map_err(|text| anyhow!(text))?;
        // Queued (another game downloads): nothing on 'streaming:download' yet, 'installs:queue' shows it.
        let added = self
            .inner
            .deps
            .install_queue
            .add(InstallQueueItem {
                game_id: game_id.to_string(),
                title: display_title(&target.game),
                kind: InstallQueueEntryKind::HostRom,
                source: InstallQueueEntrySource::Host,
                from: target.h.name,
            })
            .await;
        match added.error.filter(|e| !e.is_empty()) {
            Some(error) => Err(anyhow!(error)),
            None => Ok(()),
        }
    }

    /// Out of the install queue: a waiting download leaves it, the running one is cancelled.
    pub async fn cancel_remote_rom_download(&self, game_id: &str) {
        self.inner.deps.install_queue.remove(game_id);
    }

    /// `media://remote/<hostId>/<hostGameId>/<kind>[?v=<rev>]`: the cached file (fetched from the host first), or None.
    /// With the host's revision of the image, a cached file of another revision is replaced by the host's current one.
    pub async fn remote_media(
        &self,
        host_id: &str,
        host_game_id: &str,
        kind: &str,
        rev: Option<&str>,
    ) -> Option<PathBuf> {
        self.inner.ready().await;
        self.inner
            .remote_media_file(host_id, host_game_id, kind, rev)
            .await
    }

    /// The PC goes to sleep: hosting stops (listeners, port mapping, Sunshine) and the refresh pauses.
    pub fn suspend(&self) {
        {
            let mut st = self.inner.state();
            if !st.started || st.disposed {
                return;
            }
            st.suspended = true;
            set_timer(&mut st.refresh_timer, None);
            set_timer(&mut st.retry_timer, None);
        }
        self.inner.abort_emulation_sync();
        self.inner.apply_host_setting();
    }

    pub fn resume(&self) {
        {
            let mut st = self.inner.state();
            if !st.started || st.disposed {
                return;
            }
            st.suspended = false;
            // Waking: the network comes back over a few seconds, so a failed first refresh retries soon again.
            st.retry_ms = RETRY_FIRST_MS;
        }
        self.inner.apply_host_setting();
        self.inner.start_refresh_timer();
        self.inner.refresh_remote(false);
    }

    /// PlayOut quits: stop everything and delete the router mapping (the caller caps the wait).
    pub async fn dispose(&self) {
        self.inner.dispose().await;
    }

    /// Files a paired client is downloading from this PC right now (absolute paths).
    pub fn files_being_sent(&self) -> Vec<PathBuf> {
        let server = self.inner.state().server.clone();
        server.map(|s| s.files_being_sent()).unwrap_or_default()
    }

    /// "Delete from this PC" of this game: a background fetch of its missing updates and DLC stops (its half-fetched
    /// files go), and none starts for it for a while, so nothing comes back once it is deleted.
    pub async fn stop_updates_fetch(&self, game_id: &str) {
        let stopped = self.inner.stop_updates_fetch(Some(game_id), true);
        stopped.await;
    }

    /// The Emulation folder is being moved (Settings > Library): no sync pass starts (one under way stops) and the host
    /// refuses its clients' sync requests (busy) until the returned function is called.
    pub fn hold_emulation_sync(&self) -> Unsubscribe {
        self.inner.state().emu_holds += 1;
        self.inner.abort_emulation_sync();
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let free = {
                let mut st = inner.state();
                st.emu_holds = st.emu_holds.saturating_sub(1);
                st.emu_holds == 0
            };
            if free {
                inner.sync_emulation_soon(5000);
            }
        })
    }

    /// Settles when the host side finished applying the last setting change (tests).
    pub async fn idle(&self) {
        let host_task = self.inner.state().host_task.clone();
        host_task.await;
    }
}
