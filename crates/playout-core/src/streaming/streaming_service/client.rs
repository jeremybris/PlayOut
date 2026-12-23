//! The client side's hosts: reaching them, their offers (and the copies on disk), their logins, and the refresh that
//! keeps it all up to date.

use super::handlers::their_clock;
use super::*;

impl Inner {
    /// The first of the host's addresses that answers (the one that worked last first).
    pub(super) async fn reach(
        self: &Arc<Self>,
        h: &StoredHost,
    ) -> anyhow::Result<(Arc<dyn HostConnection>, String)> {
        let rt = self.runtime(&h.id);
        let known: Vec<String> = [&h.lan_address, &h.wan_address]
            .into_iter()
            .flatten()
            .filter(|a| !a.is_empty())
            .cloned()
            .collect();
        let preferred = rt.lock().preferred.clone();
        let candidates: IndexSet<String> = preferred
            .into_iter()
            .chain(known.iter().cloned())
            .filter(|a| known.contains(a))
            .collect();
        if candidates.is_empty() {
            return Err(anyhow!(
                tr!("mainStreaming.hosts.noAddress", "name" => &h.name)
            ));
        }
        let mut last: Option<anyhow::Error> = None;
        let mut errors: Vec<String> = Vec::new();
        for address in candidates {
            let conn = self.connect(h, &address);
            let answered = async {
                let info = conn.info().await?;
                if info.id != h.id {
                    return Err(anyhow!(tr!(
                        "mainStreaming.hosts.otherComputer",
                        "address" => &address
                    )));
                }
                Ok(info)
            }
            .await;
            match answered {
                Ok(info) => {
                    let shown_offline = {
                        let mut rt = rt.lock();
                        rt.preferred = Some(address.clone());
                        rt.last_warn = None;
                        !rt.online
                    };
                    self.host_seen(h);
                    // Reached outside a refresh (a stream, a download, Scan's media) while shown offline: its games and
                    // the "cannot be reached" note are brought up to date now, not at the next refresh.
                    let refresh = shown_offline && {
                        let st = self.state();
                        st.refreshing.is_none() && st.started && !st.disposed
                    };
                    if refresh {
                        self.refresh_remote(false);
                    }
                    self.learn_wan_address(h, info.external_ip.as_deref()).await;
                    return Ok((conn, address));
                }
                Err(err) => {
                    let place = if h.lan_address.as_deref() == Some(address.as_str()) {
                        "home network"
                    } else {
                        "internet"
                    };
                    errors.push(format!("{place} {address}: {}", message(&err)));
                    last = Some(err);
                }
            }
        }
        let last = last.unwrap_or_else(|| anyhow!("no address answered"));
        if last.downcast_ref::<CertificateMismatchError>().is_some() {
            return Err(last);
        }
        // Every address's error: the last one alone (the internet address, refused from inside the same home) hid why
        // the home-network address did not answer.
        let warning = format!("{} cannot be reached ({})", h.name, errors.join("; "));
        let again = rt.lock().last_warn.as_deref() == Some(warning.as_str());
        if again {
            self.log.debug(&warning);
        } else {
            self.log.warn(&warning);
        }
        rt.lock().last_warn = Some(warning);
        Err(HostUnreachableError(tr!(
            "mainStreaming.hosts.offline",
            "name" => &h.name,
            "error" => friendly_net_error(&last)
        ))
        .into())
    }

    pub(super) fn connect(&self, h: &StoredHost, address: &str) -> Arc<dyn HostConnection> {
        self.io.host_client.connect(ConnectOptions {
            address: address.to_string(),
            port: h.port,
            fingerprint: h.fingerprint.clone(),
            token: h.token.clone(),
        })
    }

    /// The host's current internet address, from its pinned info answer: home IPs change, and a host paired on the LAN
    /// before its port forwarding worked had none. A typed internet name (DNS) is kept: only an IP is replaced.
    async fn learn_wan_address(&self, h: &StoredHost, external_ip: Option<&str>) {
        let Some(external_ip) = external_ip.filter(|ip| is_ipv4(ip) && !is_lan_address(ip)) else {
            return;
        };
        let stored = h.wan_address.as_deref().filter(|a| !a.is_empty());
        if stored.is_some_and(|wan| wan == external_ip || !is_ipv4(wan)) {
            return;
        }
        let (id, address) = (h.id.clone(), external_ip.to_string());
        let saved = self
            .store()
            .update(Box::new(move |d| {
                if let Some(x) = d.hosts.iter_mut().find(|y| y.id == id) {
                    let kept = x.wan_address.as_deref().filter(|a| !a.is_empty());
                    if kept.map_or(true, is_ipv4) {
                        x.wan_address = Some(address);
                    }
                }
            }))
            .await;
        match saved {
            Ok(()) => self
                .log
                .info(format!("{}'s internet address is now known", h.name)),
            Err(err) => self.log.warn(format!(
                "saving {}'s internet address: {}",
                h.name,
                message(&err)
            )),
        }
    }

    /// That computer is also this PC's client (an old two-way pairing): its games are not taken, nor shown.
    pub(super) fn is_my_client(&self, host_id: &str) -> bool {
        self.store().get().clients.iter().any(|c| c.id == host_id)
    }

    fn offer_file(&self, host_id: &str) -> PathBuf {
        self.deps
            .data_dir
            .join("offers")
            .join(format!("{host_id}.json"))
    }

    /// The host's last offer on disk: its games still show after a restart away from it (until it answers again). With
    /// the host's clock difference when it sent its clock (`{ games, skewMs }`), so its games keep their last played
    /// while it is away; the bare list is the offer of a host that sent none.
    async fn save_offer(
        &self,
        host_id: &str,
        games: &[Value],
        skew_ms: Option<f64>,
    ) -> anyhow::Result<()> {
        // Not once disposed (a refresh that was still running): nothing is written to the data folder after dispose().
        if self.state().disposed {
            return Ok(());
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SavedOffer<'a> {
            games: &'a [Value],
            skew_ms: Value,
        }
        let text = match skew_ms {
            None => serde_json::to_vec(games)?,
            Some(skew_ms) => serde_json::to_vec(&SavedOffer {
                games,
                skew_ms: js_number(skew_ms),
            })?,
        };
        let file = self.offer_file(host_id);
        if let Some(dir) = file.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let part = file.with_extension("json.tmp");
        tokio::fs::write(&part, text).await?;
        tokio::fs::rename(&part, &file).await?;
        Ok(())
    }

    /// Save the offer on its own; dispose() waits for the ones being written, so none lands in the data folder after
    /// it.
    fn save_offer_soon(self: &Arc<Self>, h: &StoredHost, games: Offer, skew_ms: Option<f64>) {
        let inner = self.clone();
        let (host_id, name) = (h.id.clone(), h.name.clone());
        let mut st = self.state();
        st.next_job += 1;
        let job = st.next_job;
        let save = self.share_done(async move {
            if let Err(err) = inner.save_offer(&host_id, &games, skew_ms).await {
                inner
                    .log
                    .debug(format!("saving {name}'s games: {}", message(&err)));
            }
            inner.state().offer_saves.remove(&job);
        });
        st.offer_saves.insert(job, save);
    }

    pub(super) async fn drop_saved_offer(&self, host_id: &str) {
        let _ = tokio::fs::remove_file(self.offer_file(host_id)).await;
    }

    /// The saved offers of the hosts not heard from yet this run.
    pub(super) async fn load_saved_offers(&self) {
        for h in self.store().get().hosts {
            let rt = self.runtime(&h.id);
            if rt.lock().offer.is_some() || !HOST_ID.is_match(&h.id) {
                continue;
            }
            // None saved yet: an error like any other.
            let Some(saved) = read_json::<Value>(self.offer_file(&h.id)).await else {
                continue;
            };
            let mut rt = rt.lock();
            if rt.offer.is_some() {
                continue;
            }
            match saved {
                Value::Array(games) => rt.offer = Some(Arc::new(games)),
                Value::Object(mut saved) => {
                    let Some(Value::Array(games)) = saved.remove("games") else {
                        continue;
                    };
                    rt.offer = Some(Arc::new(games));
                    if let Some(skew_ms) = saved.get("skewMs").and_then(Value::as_f64) {
                        rt.skew_ms = Some(skew_ms);
                    }
                }
                _ => {}
            }
        }
    }

    // --- the IGDB login, both ways (igdb_login_sync.rs) ---------------------------------------------------------------

    /// Settings changed: when it is the user's change of this PC's IGDB pair, the quiet time starts.
    pub(super) fn note_settings_igdb(&self, next: &Settings) {
        let key = igdb_pair_key(next);
        let now = self.now();
        let mut st = self.state();
        if key == st.igdb_seen_key {
            return;
        }
        let adopted = st.igdb_adopted_key.as_ref() == Some(&key);
        st.igdb_seen_key = key;
        if !adopted {
            st.igdb_edited_at = now;
        }
    }

    /// Whether the user changed this PC's pair within IGDB_EDIT_QUIET_MS: no other PC's pair replaces it meanwhile.
    fn igdb_edit_recent(&self) -> bool {
        let edited_at = self.state().igdb_edited_at;
        edited_at > 0 && self.now() - edited_at < IGDB_EDIT_QUIET_MS
    }

    /// A pair being typed (changed lately, and Twitch has not given it a token): not exchanged until it settles.
    pub(super) fn igdb_editing(&self) -> bool {
        self.igdb_edit_recent() && self.own_igdb().works != IgdbLoginStatus::Works
    }

    pub(super) fn own_igdb(&self) -> IgdbLoginSide {
        own_igdb_login(&self.settings().scrapers.igdb, |id, secret| {
            match &self.deps.igdb_login {
                Some(dep) => (dep.status)(id, secret),
                None => IgdbLoginStatus::Unknown,
            }
        })
    }

    /// One token request with this PC's own pair, once per pair a run (a refusal or a token is then known).
    async fn verify_own_igdb(&self, mine: &IgdbLoginSide) {
        let Some(dep) = &self.deps.igdb_login else {
            return;
        };
        if mine.client_id.is_empty() || mine.client_secret.is_empty() {
            return;
        }
        let key = igdb_login_key(&mine.client_id, &mine.client_secret);
        if !self.state().igdb_verified.insert(key) {
            return;
        }
        // On its own: the request goes on (and is remembered) after the wait is over.
        let verify = spawn_awaited((dep.verify)());
        let _ = timeout(Duration::from_millis(IGDB_VERIFY_MS), verify).await;
    }

    /// Decide on another PC's IGDB login (pick_igdb_login) and take it when it wins; whether it was taken. The caller
    /// holds `igdb_turn`: one decision at a time.
    pub(super) async fn decide_igdb_login(
        &self,
        theirs: &IgdbLoginSide,
        i_am_host: bool,
        pc_name: &str,
    ) -> bool {
        let Some(dep) = &self.deps.igdb_login else {
            return false;
        };
        if self.state().disposed {
            return false;
        }
        let options = |verified: Option<bool>| {
            let status = dep.status.clone();
            PickIgdbLoginOptions {
                i_am_host,
                rejected_here: Arc::new(move |id: &str, secret: &str| {
                    status(id, secret) == IgdbLoginStatus::Rejected
                }),
                verified,
            }
        };
        let mut choice = pick_igdb_login(&self.own_igdb(), theirs, options(None));
        if choice == IgdbLoginChoice::VerifyMine {
            self.verify_own_igdb(&self.own_igdb()).await;
            if self.state().disposed {
                return false;
            }
            // This PC's pair as it is now (the user may have changed it meanwhile).
            choice = pick_igdb_login(&self.own_igdb(), theirs, options(Some(true)));
        }
        // Never over a pair the user is typing here (the new Client ID before its secret, say).
        if choice != IgdbLoginChoice::Take || self.igdb_edit_recent() {
            return false;
        }
        let key = igdb_login_key(&theirs.client_id, &theirs.client_secret);
        self.state().igdb_adopted_key = Some(key);
        (dep.adopt)(IgdbCredentials {
            client_id: theirs.client_id.clone(),
            client_secret: theirs.client_secret.clone(),
            changed_at: Some(if theirs.changed_at > 0 {
                iso(theirs.changed_at)
            } else {
                String::new()
            }),
        });
        // Never the values: only where the login came from.
        self.log.info(format!("IGDB login taken from {pc_name}"));
        self.deps.events.emit(PlayOutEvent::StreamingIgdbLogin(
            StreamingIgdbLoginPayload {
                pc_name: pc_name.to_string(),
            },
        ));
        true
    }

    /// The IGDB login with a paired host: this PC's pair goes to the host, which takes it when it wins and answers with
    /// its own, which this PC takes when that wins. False ('old' in the original): the host (or this PC's setup) does
    /// not know the exchange, and the IGDB login is filled from GET /v1/logins like the other services'.
    async fn exchange_igdb_login(
        self: &Arc<Self>,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
        verify_first: bool,
    ) -> anyhow::Result<bool> {
        // The exchange sends this PC's login, so only while this PC shares its logins too.
        if self.deps.igdb_login.is_none() || !self.settings().streaming.share_logins {
            return Ok(false);
        }
        if self.is_my_client(&h.id) {
            return Ok(true);
        }
        let _one_at_a_time = self.igdb_turn.lock().await;
        // A pair just typed here is tried first, so the host learns whether it works (a pair refused before too: the
        // user may have typed it again because it works now).
        if verify_first {
            let mine = self.own_igdb();
            if mine.works != IgdbLoginStatus::Works {
                self.verify_own_igdb(&mine).await;
            }
        }
        // A pair being typed waits (the push at the end of the wait sends it): neither sent nor replaced meanwhile.
        if self.igdb_editing() {
            let settles_at = self.state().igdb_edited_at + IGDB_EDIT_QUIET_MS;
            self.igdb_push_at(settles_at - self.now());
            return Ok(true);
        }
        let sent = self.now();
        let wire = serde_json::to_value(igdb_login_wire(&self.own_igdb(), sent))?;
        let answer = match conn.igdb_login(&wire).await? {
            IgdbLoginAnswer::Old => return Ok(false),
            IgdbLoginAnswer::Off => return Ok(true),
            IgdbLoginAnswer::Answer(answer) => Value::Object(answer),
        };
        if self.state().disposed {
            return Ok(true);
        }
        let skew = self.skew_of(answer.get("now"), sent);
        if let Some(theirs) = parse_igdb_login(&answer, self.now(), whole_ms(skew)) {
            self.decide_igdb_login(&theirs, false, &h.name).await;
        }
        Ok(true)
    }

    /// The host's clock against this PC's (taken half way through the request sent at `sent`); 0 when it sent none.
    pub(super) fn skew_of(&self, their_now: Option<&Value>, sent: i64) -> f64 {
        let mid = (sent + self.now()) as f64 / 2.0;
        their_clock(their_now, mid) - mid
    }

    /// This PC's IGDB login changed: every reachable host gets it shortly.
    pub(super) fn igdb_login_changed_soon(self: &Arc<Self>) {
        self.igdb_push_at(IGDB_PUSH_DELAY_MS);
    }

    /// Every reachable host gets this PC's IGDB login in `delay_ms` (a later call replaces an earlier one).
    fn igdb_push_at(self: &Arc<Self>, delay_ms: i64) {
        if self.deps.igdb_login.is_none() || self.state().disposed {
            return;
        }
        let delay = delay_ms.max(IGDB_PUSH_DELAY_MS) as u64;
        let timer = self.after(delay, |inner| {
            inner.state().igdb_push_timer = None;
            if inner.asleep() || !inner.settings().streaming.share_logins {
                return;
            }
            for h in inner.reachable_hosts() {
                let task = inner.clone();
                inner.spawn(async move {
                    let pushed = async {
                        let (conn, _) = task.reach(&h).await?;
                        task.exchange_igdb_login(&h, &conn, true).await
                    }
                    .await;
                    if let Err(err) = pushed {
                        task.log
                            .debug(format!("{}'s IGDB login: {}", h.name, message(&err)));
                    }
                });
            }
        });
        set_timer(&mut self.state().igdb_push_timer, timer);
    }

    /// The hosts that answered last (and are not this PC's clients).
    pub(super) fn reachable_hosts(&self) -> Vec<StoredHost> {
        let hosts = self.store().get().hosts;
        hosts
            .into_iter()
            .filter(|h| !self.is_my_client(&h.id) && self.is_online(&h.id))
            .collect()
    }

    /// A paired host's metadata and RetroAchievements logins, for the services this PC has none of its own for
    /// (host_logins.rs), and the IGDB login both ways (exchange_igdb_login). Asked whenever the host is reached; nothing
    /// changes once this PC has them. Never logged.
    pub(super) async fn take_logins(
        self: &Arc<Self>,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
    ) -> anyhow::Result<()> {
        let Some(fill_logins) = &self.deps.fill_logins else {
            return Ok(());
        };
        // Not from a host that is also this PC's client (a pairing both ways).
        if self.is_my_client(&h.id) {
            return Ok(());
        }
        let igdb_done = match self.exchange_igdb_login(h, conn, false).await {
            Ok(done) => done,
            Err(err) => {
                self.log
                    .debug(format!("{}'s IGDB login: {}", h.name, message(&err)));
                true
            }
        };
        let theirs = conn.logins().await?;
        // This PC's logins are read after the answer, so two answers at once (pairing and a refresh) fill only once.
        let LoginsToFill { patch, filled } = logins_to_fill(
            &self.settings().scrapers,
            theirs.as_ref(),
            LoginsToFillOptions {
                skip: igdb_done.then(|| vec![SharedService::Igdb]),
            },
        );
        if filled.is_empty() {
            return Ok(());
        }
        fill_logins(patch);
        let services: Vec<String> = filled
            .iter()
            .filter_map(|s| SERVICE_NAMES.get(s))
            .map(|name| name.to_string())
            .collect();
        self.log.info(format!(
            "using {}'s logins for {}",
            h.name,
            services.join(", ")
        ));
        self.deps
            .events
            .emit(PlayOutEvent::StreamingLogins(StreamingLoginsPayload {
                host_name: h.name.clone(),
                services,
            }));
        Ok(())
    }

    // --- the refresh --------------------------------------------------------------------------------------------------

    /// The host's games, fetched. When it cannot be reached its last offer stays (shown, marked offline): one failed
    /// request over a slow internet link must not empty the library. A host that no longer knows this PC loses it.
    pub(super) async fn fetch_offer(self: &Arc<Self>, h: &StoredHost) -> bool {
        let rt = self.runtime(&h.id);
        if self.is_my_client(&h.id) {
            let mut rt = rt.lock();
            rt.online = false;
            rt.offer = None;
            rt.error = Some(tr!("mainStreaming.hosts.alsoClient", "name" => &h.name));
            return false;
        }
        let fetched = async {
            let (conn, _) = self.reach(h).await?;
            let sent = self.now();
            let answer = conn.library_at().await?;
            Ok::<_, anyhow::Error>((conn, sent, answer))
        }
        .await;
        match fetched {
            Ok((conn, sent, answer)) => {
                let games: Offer = Arc::new(answer.games);
                // The host's clock against this PC's (taken half way through the request): its games' last played are on
                // it. None from an older host: its dates are not shown (it cannot leave them out while its own sync is
                // off).
                let has_clock = answer.now.as_ref().and_then(Value::as_f64).is_some();
                let skew_ms = has_clock.then(|| self.skew_of(answer.now.as_ref(), sent));
                {
                    let mut rt = rt.lock();
                    rt.offer = Some(games.clone());
                    rt.skew_ms = skew_ms;
                    rt.online = true;
                    rt.error = None;
                }
                self.save_offer_soon(h, games, skew_ms);
                let (inner, host, link) = (self.clone(), h.clone(), conn.clone());
                self.spawn(async move {
                    if let Err(err) = inner.take_logins(&host, &link).await {
                        inner
                            .log
                            .debug(format!("{}'s logins: {}", host.name, message(&err)));
                    }
                });
                let (inner, host) = (self.clone(), h.clone());
                self.spawn(async move {
                    if let Err(err) = inner.exchange_tabs(&host, &conn).await {
                        inner
                            .log
                            .debug(format!("{}'s Library tabs: {}", host.name, message(&err)));
                    }
                });
                true
            }
            Err(err) => {
                let forgotten = err
                    .downcast_ref::<HostRequestError>()
                    .is_some_and(|e| e.status == 401);
                {
                    let mut rt = rt.lock();
                    rt.online = false;
                    if forgotten {
                        rt.offer = None;
                        rt.error = Some(tr!("mainStreaming.hosts.forgotThisPc", "name" => &h.name));
                    } else {
                        rt.error = Some(message(&err));
                    }
                }
                if forgotten {
                    let (inner, id) = (self.clone(), h.id.clone());
                    self.spawn(async move { inner.drop_saved_offer(&id).await });
                }
                false
            }
        }
    }

    /// The paired hosts that answered discovery from the LAN address already stored for them: they are up now (the
    /// first try came while their server was still starting, or a packet was lost), so they are asked again at once.
    pub(super) fn answered_at_known_address(&self, found: &[FoundHost]) -> Vec<String> {
        let hosts = self.store().get().hosts;
        found
            .iter()
            .filter(|f| {
                hosts.iter().find(|x| x.id == f.id).is_some_and(|h| {
                    same_fingerprint(&h.fingerprint, &f.fingerprint)
                        && h.lan_address.as_ref() == Some(&f.address)
                })
            })
            .map(|f| f.id.clone())
            .collect()
    }

    /// A paired host's new LAN address (DHCP), learnt from discovery. Discovery answers are unauthenticated UDP (anyone
    /// on the LAN can repeat a host's public id and fingerprint), so an address is only taken after a TLS connection to
    /// it, pinned to the host's stored certificate, answers with the host's id.
    pub(super) async fn learn_addresses(&self, found: &[FoundHost]) -> anyhow::Result<Vec<String>> {
        let hosts = self.store().get().hosts;
        let asked = found.iter().filter_map(|f| {
            let h = hosts.iter().find(|x| x.id == f.id)?;
            let new = same_fingerprint(&h.fingerprint, &f.fingerprint)
                && h.lan_address.as_ref() != Some(&f.address)
                && is_lan_address(&f.address);
            new.then(|| async move {
                let info = self.connect(h, &f.address).info().await.ok()?;
                (info.id == h.id).then(|| (h.id.clone(), f.address.clone()))
            })
        });
        let mut learnt: IndexMap<String, String> = IndexMap::new();
        // The first to answer from a host is the one kept.
        let mut answers: FuturesUnordered<_> = asked.collect();
        while let Some(answer) = answers.next().await {
            if let Some((id, address)) = answer {
                learnt.entry(id).or_insert(address);
            }
        }
        if learnt.is_empty() {
            return Ok(Vec::new());
        }
        let ids = learnt.keys().cloned().collect();
        self.store()
            .update(Box::new(move |d| {
                for h in &mut d.hosts {
                    if let Some(address) = learnt.get(&h.id) {
                        h.lan_address = Some(address.clone());
                    }
                }
            }))
            .await?;
        Ok(ids)
    }

    /// After a refresh: while a paired host is unreachable it is tried again sooner (RETRY_FIRST_MS, doubling up to
    /// RETRY_MAX_MS, without end); a host that newly stopped answering starts the delay over, so another PC that stays
    /// switched off does not slow down the retries of this one.
    pub(super) fn schedule_retry(self: &Arc<Self>) {
        let offline: HashSet<String> = self
            .store()
            .get()
            .hosts
            .into_iter()
            .filter(|h| !self.is_online(&h.id) && !self.is_my_client(&h.id))
            .map(|h| h.id)
            .collect();
        let delay = {
            let mut st = self.state();
            set_timer(&mut st.retry_timer, None);
            if offline.iter().any(|id| !st.offline_hosts.contains(id)) {
                st.retry_ms = RETRY_FIRST_MS;
            }
            let none = offline.is_empty();
            st.offline_hosts = offline;
            if none {
                st.retry_ms = RETRY_FIRST_MS;
                return;
            }
            if !st.started || st.disposed || st.suspended {
                return;
            }
            let delay = st.retry_ms;
            st.retry_ms = (st.retry_ms * 2).min(RETRY_MAX_MS);
            delay
        };
        let timer = self.after(delay, |inner| {
            inner.state().retry_timer = None;
            if !inner.asleep() {
                inner.refresh_remote(true);
            }
        });
        set_timer(&mut self.state().retry_timer, timer);
    }

    /// One refresh at a time: a call while one runs gets that one (a full refresh covers a retry's hosts too).
    pub(super) fn refresh_remote(self: &Arc<Self>, retry: bool) -> SharedDone {
        let mut st = self.state();
        if let Some(running) = &st.refreshing {
            return running.clone();
        }
        // The hosts as they are now, not when the task runs: a host paired meanwhile fetches its own games.
        let offline_before = retry.then(|| st.offline_hosts.clone());
        let hosts: Vec<StoredHost> = self
            .store()
            .get()
            .hosts
            .into_iter()
            .filter(|h| {
                offline_before
                    .as_ref()
                    .map_or(true, |ids| ids.contains(&h.id))
            })
            .collect();
        let inner = self.clone();
        let task = self.share_done(async move {
            // PORT-NOTE: a refresh that could not save what it learnt (the secrets file) is logged here; the original
            // passed the error to whoever waited for the refresh, or to nobody.
            // One that broke off ends too: the next refresh must not wait for it.
            match catch_panic_async(inner.do_refresh(hosts, offline_before)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => inner
                    .log
                    .warn(format!("refreshing the hosts: {}", message(&err))),
                Err(_) => inner.log.error("refreshing the hosts broke off"),
            }
            inner.state().refreshing = None;
        });
        st.refreshing = Some(task.clone());
        task
    }

    /// Refreshes `hosts`. `offline_before`: the sooner retry while a host is unreachable (schedule_retry), with the hosts
    /// that were unreachable. Only those are asked again, and nothing else of a refresh runs (last_seen, the library
    /// rebuild, the art and Emulation syncs) unless one of them answered: a paired PC that stays switched off must not
    /// make the online ones sync every 2 minutes.
    async fn do_refresh(
        self: &Arc<Self>,
        hosts: Vec<StoredHost>,
        offline_before: Option<HashSet<String>>,
    ) -> anyhow::Result<()> {
        let answered = join_all(hosts.iter().map(|h| self.fetch_offer(h))).await;
        let failed: Vec<&String> = hosts
            .iter()
            .zip(answered)
            .filter(|(_, answered)| !answered)
            .map(|(h, _)| &h.id)
            .collect();
        // A host that moved to another address on the LAN (a new DHCP lease) answers discovery from there.
        let look = !failed.is_empty() && {
            let st = self.state();
            st.started && !st.disposed
        };
        if look {
            let found = self.discover(Some(2000)).await;
            let known = self.answered_at_known_address(&found);
            let moved = self.learn_addresses(&found).await?;
            let again: IndexSet<String> = moved
                .into_iter()
                .chain(known)
                .filter(|id| failed.contains(&id))
                .collect();
            let again: Vec<StoredHost> =
                again.iter().filter_map(|id| self.stored_host(id)).collect();
            join_all(again.iter().map(|h| self.fetch_offer(h))).await;
        }
        self.schedule_retry();
        if let Some(before) = &offline_before {
            if !before.iter().any(|id| self.is_online(id)) {
                // Still unreachable: nothing the user sees changed (fetch_offer kept their last games and error).
                self.emit_status();
                return Ok(());
            }
        }
        let online: HashSet<String> = self
            .store()
            .get()
            .hosts
            .into_iter()
            .filter(|h| self.is_online(&h.id))
            .map(|h| h.id)
            .collect();
        let any_online = !online.is_empty();
        if any_online {
            let seen = iso(self.now());
            self.store()
                .update(Box::new(move |d| {
                    for h in d.hosts.iter_mut().filter(|h| online.contains(&h.id)) {
                        h.last_seen = Some(seen.clone());
                    }
                }))
                .await?;
        }
        self.rebuild();
        self.emit_status();
        self.offers_loaded.cancel();
        self.first_refresh.cancel();
        if any_online {
            self.sync_from_hosts();
            self.fetch_missing_updates();
            self.sync_emulation();
            // After rebuild(): the favourites, the play time and the review scores need the hosts' fresh offers.
            self.exchange_now(Exchange::Favorites);
            self.exchange_now(Exchange::Playtime);
            self.exchange_now(Exchange::ReviewScores);
            self.exchange_now(Exchange::SteamAchievements);
        }
        Ok(())
    }

    /// The hosts that answer on the local network.
    pub(super) async fn discover(&self, timeout_ms: Option<u64>) -> Vec<FoundHost> {
        let port = self.settings().streaming.host_port + 1;
        (self.io.discover_hosts)(DiscoverOptions {
            port: u16::try_from(port).unwrap_or_default(),
            timeout_ms,
            targets: None,
            create_socket: None,
            log: Some(self.log.clone()),
        })
        .await
    }
}

/// The IGDB pair of the settings, as a hash.
pub(super) fn igdb_pair_key(s: &Settings) -> String {
    igdb_login_key(&s.scrapers.igdb.client_id, &s.scrapers.igdb.client_secret)
}
