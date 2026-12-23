//! What the client side keeps the same with its hosts, one exchange for each: the Library tabs, the favourites, the
//! IGDB review scores, the Steam achievements scan's answers, and the play time.

use super::handlers::counted;
use super::*;

/// The exchanges with every reachable host that run as a pass (one host at a time, one pass at a time).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Exchange {
    Favorites,
    ReviewScores,
    SteamAchievements,
    Playtime,
    Tabs,
}

impl Exchange {
    /// Its name in the log.
    fn what(self) -> &'static str {
        match self {
            Exchange::Favorites => "favourites",
            Exchange::ReviewScores => "review scores",
            Exchange::SteamAchievements => "Steam achievements",
            Exchange::Playtime => "play time",
            Exchange::Tabs => "Library tabs",
        }
    }
}

/// A pass of an [`Exchange`]: whether one runs, whether another follows it, and the wait of a debounced one.
#[derive(Default)]
pub(super) struct Pass {
    pub running: bool,
    pub again: bool,
    pub timer: Timer,
}

/// Where the sessions of one of this PC's games go: the host's copies, and this PC's copy.
struct ToHost {
    group: Arc<FavoriteGroup>,
    copy: Game,
}

/// Where the sessions of one of the host's games go: this PC's copies, and the one that takes them.
struct ToLocal {
    group: Arc<FavoriteGroup>,
    pick: Game,
}

/// A paired PC's session as one of this PC's game `game_id`.
pub(super) fn synced_session(s: WireSession, game_id: String) -> SyncedSession {
    SyncedSession {
        id: s.id,
        game_id,
        started_at: s.started_at,
        ended_at: s.ended_at,
        minutes: s.minutes,
        store: s.store,
    }
}

fn to_values<T: Serialize>(items: impl IntoIterator<Item = T>) -> anyhow::Result<Vec<Value>> {
    items
        .into_iter()
        .map(|item| serde_json::to_value(item).map_err(anyhow::Error::from))
        .collect()
}

impl Inner {
    // --- passes -------------------------------------------------------------------------------------------------------

    /// Whether this PC has what the exchange needs.
    fn exchanges(&self, what: Exchange) -> bool {
        match what {
            Exchange::Favorites => self
                .deps
                .library
                .has(OptionalLibraryPart::SetSyncedFavorite),
            Exchange::ReviewScores => self.deps.fill_review_scores.is_some(),
            Exchange::SteamAchievements => self.deps.steam_achievements.is_some(),
            Exchange::Playtime => self.playtime_state.is_some(),
            Exchange::Tabs => self.tabs_sync.is_some(),
        }
    }

    /// The exchange with every reachable host, one at a time (one pass at a time: a call while one runs makes another
    /// follow it).
    pub(super) fn exchange_now(self: &Arc<Self>, what: Exchange) {
        if !self.exchanges(what) {
            return;
        }
        {
            let mut st = self.state();
            if st.disposed || st.suspended || (what == Exchange::Playtime && !st.playtime_loaded) {
                return;
            }
            let pass = st.passes.entry(what).or_default();
            if pass.running {
                pass.again = true;
                return;
            }
            pass.running = true;
        }
        let inner = self.clone();
        self.spawn(async move {
            if catch_panic_async(inner.exchange_pass(what)).await.is_err() {
                inner
                    .log
                    .error(format!("the {} exchange broke off", what.what()));
            }
            let again = {
                let mut st = inner.state();
                let disposed = st.disposed;
                let pass = st.passes.entry(what).or_default();
                pass.running = false;
                let again = pass.again && !disposed;
                if again {
                    pass.again = false;
                }
                again
            };
            if again {
                inner.exchange_now(what);
            }
        });
    }

    async fn exchange_pass(self: &Arc<Self>, what: Exchange) {
        let streaming = self.settings().streaming;
        let on = match what {
            Exchange::Favorites => streaming.sync_favorites,
            Exchange::Playtime => streaming.sync_playtime,
            Exchange::Tabs => streaming.sync_library_tabs,
            Exchange::ReviewScores | Exchange::SteamAchievements => true,
        };
        if !on {
            return;
        }
        for h in self.reachable_hosts() {
            if self.state().disposed || self.stored_host(&h.id).is_none() {
                continue;
            }
            if let Err(err) = self.exchange_with(what, &h).await {
                self.log
                    .debug(format!("{}'s {}: {}", h.name, what.what(), message(&err)));
            }
        }
    }

    async fn exchange_with(self: &Arc<Self>, what: Exchange, h: &StoredHost) -> anyhow::Result<()> {
        match what {
            Exchange::Favorites => {
                let (conn, _) = self.reach(h).await?;
                self.exchange_favorites(h, &conn).await
            }
            Exchange::ReviewScores => self.exchange_review_scores(h).await,
            Exchange::SteamAchievements => self.exchange_steam_achievements(h).await,
            Exchange::Playtime => {
                let (conn, _) = self.reach(h).await?;
                self.exchange_playtime(h, &conn).await
            }
            Exchange::Tabs => {
                let (conn, _) = self.reach(h).await?;
                self.exchange_tabs(h, &conn).await
            }
        }
    }

    /// A pass after `ms` (debounced: a burst of changes, or several games ending close together, sends once).
    pub(super) fn exchange_soon(self: &Arc<Self>, what: Exchange, ms: u64) {
        if !self.exchanges(what) || self.state().disposed {
            return;
        }
        let timer = self.after(ms, move |inner| {
            inner.state().passes.entry(what).or_default().timer = None;
            inner.exchange_now(what);
        });
        set_timer(
            &mut self.state().passes.entry(what).or_default().timer,
            timer,
        );
    }

    /// The host's offer in hand, its broken entries left out.
    fn sanitized_offer(&self, host_id: &str) -> Vec<HostGame> {
        let offer = self.runtime(host_id).lock().offer.clone();
        offer
            .iter()
            .flat_map(|games| games.iter())
            .filter_map(|raw| sanitize_host_game(raw))
            .collect()
    }

    /// The games both PCs have, matched here (the host never sees this PC's games).
    fn shared_groups(&self, offer: &[HostGame]) -> Vec<FavoriteGroup> {
        let matches = local_matches(&self.deps.library.games(), offer);
        favorite_groups(offer, &matches)
    }

    // --- the Library tabs (library_tabs_sync.rs) ----------------------------------------------------------------------

    /// The Library tabs with a paired host: this PC's copy is sent, the host's comes back, and the newer one wins on
    /// both PCs (a tie: the host's). Asked whenever the host is reached and shortly after the tabs change here.
    pub(super) async fn exchange_tabs(
        &self,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
    ) -> anyhow::Result<()> {
        let on = || self.settings().streaming.sync_library_tabs;
        let Some(tabs_sync) = self.tabs_sync.as_ref().filter(|_| self.state().tabs_loaded) else {
            return Ok(());
        };
        if !on() || self.is_my_client(&h.id) {
            return Ok(());
        }
        let Some(doc) = tabs_sync.doc() else {
            return Ok(());
        };
        let sent = self.now();
        let answer = conn.library_tabs(&serde_json::to_value(doc)?, sent).await?;
        let Some(answer) = answer.filter(|_| !self.state().disposed && on()) else {
            return Ok(());
        };
        let skew_ms = self.skew_of(answer.now.as_ref(), sent);
        tabs_sync.offer(
            &answer.doc,
            TabsOfferFrom {
                name: h.name.clone(),
                is_host: true,
                skew_ms: Some(whole_ms(skew_ms)),
            },
        );
        Ok(())
    }

    // --- the favourites (favorites_sync.rs) ---------------------------------------------------------------------------

    /// The favourites with a paired host: the groups whose favourite differs from the host's offer are proposed to the
    /// host, which takes the newer ones and answers with its favourites; then each group takes the host's when it is
    /// newer. Asked after each refresh that reached the host, and shortly after a favourite changes here.
    async fn exchange_favorites(
        self: &Arc<Self>,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
    ) -> anyhow::Result<()> {
        let library = &self.deps.library;
        let on = || self.settings().streaming.sync_favorites;
        if !on() || self.is_my_client(&h.id) {
            return Ok(());
        }
        let groups = self.shared_groups(&self.sanitized_offer(&h.id));
        let proposed = to_values(groups.iter().flat_map(proposals).take(MAX_FAVORITE_ENTRIES))?;
        let sent = self.now();
        let answer = conn.favorites(&proposed, sent).await?;
        let Some(answer) = answer.filter(|_| !self.state().disposed && on()) else {
            return Ok(());
        };
        let skew_ms = self.skew_of(answer.now.as_ref(), sent);
        let Some(theirs) = parse_favorite_entries(&answer.entries, self.now(), skew_ms) else {
            self.log
                .debug(format!("ignored {}'s favourites: not a valid list", h.name));
            return Ok(());
        };
        let by_id: HashMap<String, FavoriteEntry> =
            theirs.into_iter().map(|e| (e.id.clone(), e)).collect();
        let mut taken = 0;
        for group in &groups {
            // This PC's copies as they are now (the user may have changed one meanwhile).
            let local: Vec<Game> = group
                .local
                .iter()
                .filter_map(|g| library.get_game(&g.id))
                .collect();
            let states: Vec<FavoriteState> = group
                .host
                .iter()
                .map(|g| match by_id.get(&g.id) {
                    Some(e) => e.state(),
                    None => FavoriteState {
                        favorite: false,
                        at: 0,
                    },
                })
                .collect();
            let host = combined_states(&states);
            if pick_favorite(&combined_favorite(&local), &host, true) != FavoritePick::Theirs {
                continue;
            }
            let mut changed = false;
            for c in copies_to_change(&local, host.favorite) {
                changed |= library.set_synced_favorite(&c.id, c.favorite, host.at);
            }
            if changed {
                taken += 1;
            }
        }
        // The host-only games' cards show the host's favourites as they are now.
        if self.patch_offer_favorites(&h.id, &by_id) {
            self.rebuild();
        }
        if taken > 0 {
            self.log.info(format!(
                "Favourites taken from {}: {}",
                h.name,
                counted(taken, "game")
            ));
        }
        Ok(())
    }

    /// The host's offer (in hand) with the favourites its answer gave; whether any changed.
    fn patch_offer_favorites(&self, host_id: &str, by_id: &HashMap<String, FavoriteEntry>) -> bool {
        let Some(rt) = self.state().runtimes.get(host_id).cloned() else {
            return false;
        };
        let mut rt = rt.lock();
        let Some(offer) = &mut rt.offer else {
            return false;
        };
        let favorite_of = |id: &str| by_id.get(id).is_some_and(|e| e.favorite);
        // Looked at first: the list is only copied (it may be being saved) when something changes.
        let changes: Vec<(usize, bool)> = offer
            .iter()
            .enumerate()
            .filter_map(|(i, raw)| {
                let favorite = favorite_of(raw.get("id")?.as_str()?);
                let shown = raw.get("favorite").and_then(Value::as_bool) == Some(true);
                (shown != favorite).then_some((i, favorite))
            })
            .collect();
        if changes.is_empty() {
            return false;
        }
        let games = Arc::make_mut(offer);
        for (i, favorite) in changes {
            if let Some(game) = games.get_mut(i).and_then(Value::as_object_mut) {
                game.insert("favorite".to_string(), Value::Bool(favorite));
            }
        }
        true
    }

    /// set_remote_favorite: on every host that offers the host-only game.
    pub(super) async fn set_remote_favorite(
        self: &Arc<Self>,
        game_id: &str,
        favorite: bool,
    ) -> anyhow::Result<()> {
        self.ready().await;
        if !self.settings().streaming.sync_favorites {
            return Err(anyhow!(tr!("mainStreaming.favourites.needSync")));
        }
        let parsed = parse_remote_game_id(game_id)
            .ok_or_else(|| anyhow!(tr!("mainStreaming.favourites.notHostGame")))?;
        let mut targets = self.hosts_with(game_id);
        if !targets.iter().any(|t| t.host_id == parsed.host_id) {
            targets.insert(0, parsed);
        }
        let mut done = 0;
        let mut failure: Option<String> = None;
        for t in targets {
            let Some(h) = self
                .stored_host(&t.host_id)
                .filter(|h| !self.is_my_client(&h.id))
            else {
                continue;
            };
            let set = async {
                let (conn, _) = self.reach(&h).await?;
                let sent = self.now();
                let entry = FavoriteEntry {
                    id: t.host_game_id.clone(),
                    favorite,
                    at: sent,
                };
                conn.favorites(&to_values([entry])?, sent).await
            }
            .await;
            match set {
                Ok(Some(answer)) => {
                    let entries = parse_favorite_entries(&answer.entries, self.now(), None);
                    let by_id: HashMap<String, FavoriteEntry> = entries
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| (e.id.clone(), e))
                        .collect();
                    self.patch_offer_favorites(&h.id, &by_id);
                    done += 1;
                }
                Ok(None) => {
                    failure = Some(tr!("mainStreaming.favourites.hostOff", "name" => &h.name));
                }
                Err(err) => {
                    failure = Some(tr!(
                        "mainStreaming.hosts.unreachable",
                        "name" => &h.name,
                        "error" => message(&err)
                    ));
                }
            }
        }
        if done == 0 {
            let text = failure.unwrap_or_else(|| tr!("mainStreaming.hosts.noneOffers"));
            return Err(anyhow!(text));
        }
        self.rebuild();
        Ok(())
    }

    /// The hosts that have the game, and its id on each (also_on_host).
    fn hosts_with(&self, game_id: &str) -> Vec<RemoteGameId> {
        let st = self.state();
        st.remote
            .also_on_host
            .get(game_id)
            .into_iter()
            .flatten()
            .map(|info| RemoteGameId {
                host_id: info.host_id.clone(),
                host_game_id: info.host_game_id.clone(),
            })
            .collect()
    }

    /// achievements_for: a host-only game's achievements, asked of each host that has it in turn
    /// (host_achievements.rs). Only of a game shown here: none while host games are hidden, or after the host was
    /// unpaired.
    pub(super) async fn achievements_for(
        self: &Arc<Self>,
        game_id: &str,
    ) -> anyhow::Result<Option<AchievementsInfo>> {
        self.ready().await;
        let Some(parsed) = parse_remote_game_id(game_id) else {
            return Ok(None);
        };
        if !self.state().remote.games.iter().any(|g| g.id == game_id) {
            return Ok(None);
        }
        let mut targets = self.hosts_with(game_id);
        if !targets.contains(&parsed) {
            targets.insert(0, parsed);
        }
        let mut failure: Option<String> = None;
        let mut asked = false;
        for t in targets {
            if self.state().disposed {
                break;
            }
            let Some(h) = self
                .stored_host(&t.host_id)
                .filter(|h| !self.is_my_client(&h.id))
            else {
                continue;
            };
            let answer = async {
                let (conn, _) = self.reach(&h).await?;
                conn.achievements(&t.host_game_id).await
            }
            .await;
            match answer {
                Ok(raw) => {
                    asked = true;
                    if let Some(info) = sanitize_achievements_info(raw.as_ref()) {
                        return Ok(Some(info));
                    }
                    if raw.is_some_and(|raw| !raw.is_null()) {
                        self.log
                            .warn(format!("{} sent an unreadable achievements list", h.name));
                    }
                }
                Err(err) => {
                    failure = Some(tr!(
                        "mainStreaming.hosts.unreachable",
                        "name" => &h.name,
                        "error" => message(&err)
                    ));
                }
            }
        }
        match failure {
            Some(failure) if !asked => Err(anyhow!(failure)),
            _ => Ok(None),
        }
    }

    // --- the IGDB review scores (review_scores_sync.rs) ---------------------------------------------------------------

    /// The IGDB review scores with a paired host: this PC's copies of the host's games take the host's IGDB scores they
    /// have none for, and the host gets this PC's of the games its offer has none for.
    async fn exchange_review_scores(self: &Arc<Self>, h: &StoredHost) -> anyhow::Result<()> {
        let Some(fill_review_scores) = &self.deps.fill_review_scores else {
            return Ok(());
        };
        if self.is_my_client(&h.id) {
            return Ok(());
        }
        let offer = self.sanitized_offer(&h.id);
        if offer.is_empty() {
            return Ok(());
        }
        let skew_ms = self.runtime(&h.id).lock().skew_ms.unwrap_or(0.0);
        let IgdbScoreExchange { fill, send } = igdb_score_exchange(
            &offer,
            &local_matches(&self.deps.library.games(), &offer),
            whole_ms(skew_ms),
        );
        let filled = if fill.is_empty() {
            0
        } else {
            fill_review_scores(fill.iter().map(SyncedIgdbFill::from).collect()).len()
        };
        if filled > 0 {
            self.log.info(format!(
                "IGDB review scores taken from {}: {}",
                h.name,
                counted(filled, "game")
            ));
        }
        let sent_key = |e: &SyncedIgdbScore| format!("{}|{}|{}", h.id, e.id, e.score);
        let fresh: Vec<SyncedIgdbScore> = {
            let st = self.state();
            send.into_iter()
                .filter(|e| !st.scores_sent.contains(&sent_key(e)))
                .collect()
        };
        if fresh.is_empty() {
            return Ok(());
        }
        let (conn, _) = self.reach(h).await?;
        if self.state().disposed {
            return Ok(());
        }
        let Some(answer) = conn.review_scores(&to_values(&fresh)?, self.now()).await? else {
            return Ok(());
        };
        self.state().scores_sent.extend(fresh.iter().map(sent_key));
        let taken = answer.taken.as_f64().unwrap_or(0.0);
        if taken != 0.0 {
            self.log
                .info(format!("IGDB review scores given to {}: {taken}", h.name));
        }
        Ok(())
    }

    // --- the Steam achievements scan's answers (steam_achievements_sync.rs) -------------------------------------------

    /// The Steam achievements scan's answers with a paired host, both ways in one request: this PC's newer than those
    /// the host took, and the host's newer than those this PC took. Counts only while both read the same Steam account.
    async fn exchange_steam_achievements(self: &Arc<Self>, h: &StoredHost) -> anyhow::Result<()> {
        let Some(sync) = &self.deps.steam_achievements else {
            return Ok(());
        };
        if self.is_my_client(&h.id) {
            return Ok(());
        }
        let (conn, _) = self.reach(h).await?;
        if self.state().disposed {
            return Ok(());
        }
        let mine = (sync.identity)().await;
        // The account may have changed on either side since: the first exchange of a run, or after a change, sends all.
        let last = self
            .state()
            .steam_achievements
            .get(&h.id)
            .cloned()
            .unwrap_or_default();
        let own = (sync.reads)(last.sent.unwrap_or(0)).await;
        let sent = self.now();
        let answer = conn
            .steam_achievements(&SteamAchievementsRequest {
                reads: to_values(steam_reads_to_send(&own.reads, last.same.unwrap_or(false)))?,
                since: last.since.unwrap_or(0),
                steam_id64: mine.clone(),
                now: sent,
            })
            .await?;
        let Some(answer) = answer.filter(|_| !self.state().disposed) else {
            return Ok(());
        };
        let t = self.now();
        let their_now = handlers::their_clock(answer.now.as_ref(), sent as f64);
        let skew = their_now - (sent + t) as f64 / 2.0;
        let their_id = parse_steam_id(&answer.steam_id64);
        let same = same_steam_account(mine.as_deref(), their_id.as_deref());
        let theirs = parse_steam_reads(&answer.reads, t, whole_ms(skew)).unwrap_or_default();
        // The account is checked again as they are taken (a sign-out or another account meanwhile takes no counts).
        let taken = if theirs.is_empty() {
            0
        } else {
            (sync.take)(theirs, their_id).await
        };
        if taken > 0 {
            self.log.info(format!(
                "Steam achievements taken from {}: {}",
                h.name,
                counted(taken, "game")
            ));
        }
        let given = answer.taken.as_f64().unwrap_or(0.0);
        if given != 0.0 {
            self.log
                .info(format!("Steam achievements given to {}: {given}", h.name));
        }
        if last.same != Some(same) {
            // The accounts were not known to match when this request went (or they changed): start over both ways, so
            // the counts held back go now (or the next request sends the counts too).
            self.state().steam_achievements.insert(
                h.id.clone(),
                SteamExchange {
                    same: Some(same),
                    ..Default::default()
                },
            );
            if last.same.is_none() && same {
                // Another exchange right after this pass (the accounts turned out to match: the counts go now).
                self.exchange_now(Exchange::SteamAchievements);
            }
            return Ok(());
        }
        let up_to = handlers::their_clock(Some(&answer.up_to), 0.0);
        let mut st = self.state();
        let kept = st.steam_achievements.entry(h.id.clone()).or_default();
        if up_to > 0.0 {
            kept.since = Some(up_to as i64);
        }
        kept.sent = Some(own.up_to);
        Ok(())
    }

    // --- the play time (playtime_sync.rs, recency_relay.rs) -----------------------------------------------------------

    /// The library keeps play sessions and takes a paired PC's.
    pub(super) fn library_has_sessions(&self) -> bool {
        library_has_sessions(&*self.deps.library)
    }

    /// The play time with a paired host: the games both PCs have, matched here as the favourites are (the host never
    /// sees this PC's games). This PC's ended sessions of them recorded since the last exchange (a game newly matched:
    /// all of them) go to the host's copy, those taken from this host excepted; then the host's sessions of them
    /// recorded since the last exchange (a game newly matched: all of them) are taken, on one copy of the game here.
    /// Both PCs skip the sessions they already have (by id), so nothing counts twice and a repeat changes nothing.
    async fn exchange_playtime(
        &self,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
    ) -> anyhow::Result<()> {
        let still_on = || !self.state().disposed && self.settings().streaming.sync_playtime;
        let Some(playtime_state) = self
            .playtime_state
            .as_ref()
            .filter(|_| self.state().playtime_loaded)
        else {
            return Ok(());
        };
        if !self.settings().streaming.sync_playtime || self.is_my_client(&h.id) {
            return Ok(());
        }
        let library = &self.deps.library;
        // This PC's game -> the host copy its sessions go to; the host's game -> the copy here that takes its sessions
        // (the preferred copy, else an installed one, else the first): each session lands once. A session of a store
        // that reports an account total goes to the other side's copy of that store when there is one (copy_for_store):
        // that copy's store total counts it already, so it adds no minutes there.
        let mut to_host: IndexMap<String, ToHost> = IndexMap::new();
        let mut to_local: IndexMap<String, ToLocal> = IndexMap::new();
        for group in self.shared_groups(&self.sanitized_offer(&h.id)) {
            let local = &group.local;
            let pick = local
                .iter()
                .find(|l| l.user.preferred_copy == Some(true))
                .or_else(|| local.iter().find(|l| l.installed))
                .or_else(|| local.first())
                .cloned();
            let Some(pick) = pick.filter(|_| !group.host.is_empty()) else {
                continue;
            };
            let group = Arc::new(group);
            for l in &group.local {
                let to = ToHost {
                    group: group.clone(),
                    copy: l.clone(),
                };
                to_host.insert(l.id.clone(), to);
            }
            for hg in &group.host {
                let to = ToLocal {
                    group: group.clone(),
                    pick: pick.clone(),
                };
                to_local.insert(hg.id.clone(), to);
            }
        }
        let mut state = playtime_state.get(&h.id);

        // The store games the host's offer does not match: no session crosses for them, their last played does
        // (recency_relay.rs). Asked first: an older host answers none, and the sessions below go on as before.
        let goes_on = self
            .exchange_recency(h, conn, |id| !to_host.contains_key(id))
            .await?;
        if !goes_on || !still_on() {
            return Ok(());
        }

        // This PC's sessions to the host: after the cursor, and every one of a game newly matched.
        let mine = {
            let sent_games: HashSet<&str> = state.sent_games.iter().map(String::as_str).collect();
            sessions_after(
                &library.all_sessions(),
                |s| {
                    s.from.as_deref() != Some(h.id.as_str())
                        && to_host.contains_key(&s.game_id)
                        && (!sent_games.contains(s.game_id.as_str())
                            || compare_cursors(cursor_of(s).as_ref(), state.sent.as_ref()).is_gt())
                },
                None,
                usize::MAX,
            )
            .page
        };
        let mut sent_all = true;
        for (round, batch) in mine.chunks(MAX_SESSIONS_PER_REQUEST).enumerate() {
            if round == MAX_PLAYTIME_ROUNDS {
                sent_all = false;
                break;
            }
            let sessions = to_values(batch.iter().filter_map(|s| {
                let ToHost { group, copy } = to_host.get(&s.game_id)?;
                let first = group.host.first()?;
                let mut wire = to_wire(s, &first.id, Some(copy));
                wire.game = copy_for_store(&group.host, wire.store.as_deref(), first)
                    .id
                    .clone();
                Some(wire)
            }))?;
            let answer = conn
                .playtime(&PlaytimeRequest {
                    sessions: Some(sessions),
                    now: self.now(),
                    ..Default::default()
                })
                .await?;
            // Off there, or an older PlayOut: nothing more to say to it.
            if answer.is_none() || !still_on() {
                return Ok(());
            }
            let last = batch.last().and_then(cursor_of);
            if compare_cursors(last.as_ref(), state.sent.as_ref()).is_gt() {
                state.sent = last;
            }
            playtime_state.set(&h.id, state.clone());
        }
        if sent_all {
            state.sent_games = to_host.keys().cloned().collect();
            playtime_state.set(&h.id, state.clone());
        }

        // The host's sessions to this PC.
        let games: Vec<String> = to_local.keys().take(MAX_PLAYTIME_GAMES).cloned().collect();
        if games.is_empty() {
            return Ok(());
        }
        let mut taken = 0;
        let received = self
            .receive_sessions(h, conn, &games, &to_local, &mut state, &mut taken)
            .await;
        if let Ok(true) = received {
            playtime_state.set(&h.id, state);
        }
        if taken > 0 {
            self.log.info(format!(
                "Play time taken from {}: {}",
                h.name,
                counted(taken, "session")
            ));
        }
        received.map(|_| ())
    }

    /// The host's sessions of `games`: a newly matched game's whole history, then those after the cursor. Whether
    /// `state` is up to date with them (else nothing of it is kept).
    async fn receive_sessions(
        &self,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
        games: &[String],
        to_local: &IndexMap<String, ToLocal>,
        state: &mut PlaytimeHostState,
        taken: &mut usize,
    ) -> anyhow::Result<bool> {
        // A game newly matched: its whole history first (its own pass: the cursor is not moved by it).
        let mut known: HashSet<String> = state.received_games.iter().cloned().collect();
        let fresh: Vec<String> = games
            .iter()
            .filter(|id| !known.contains(*id))
            .cloned()
            .collect();
        if !fresh.is_empty() {
            let all = self
                .pull_sessions(h, conn, &fresh, None, to_local, taken)
                .await?;
            let Some((_, done)) = all else {
                return Ok(false);
            };
            if done {
                known.extend(fresh);
            }
        }
        let since = self
            .pull_sessions(h, conn, games, state.received.clone(), to_local, taken)
            .await?;
        let Some((cursor, _)) = since else {
            return Ok(false);
        };
        state.received = cursor;
        // Games no longer matched leave the list: matched again later, their whole history is asked again.
        state.received_games = games
            .iter()
            .filter(|id| known.contains(*id))
            .cloned()
            .collect();
        Ok(true)
    }

    /// The host's sessions of `ids` after `from`, page by page: the cursor reached, and whether that was all. None when
    /// the host does not sync (or no longer), or answered no valid list.
    async fn pull_sessions(
        &self,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
        ids: &[String],
        from: Option<SessionCursor>,
        to_local: &IndexMap<String, ToLocal>,
        taken: &mut usize,
    ) -> anyhow::Result<Option<(Option<SessionCursor>, bool)>> {
        let mut after = from;
        for _ in 0..MAX_PLAYTIME_ROUNDS {
            let sent = self.now();
            let answer = conn
                .playtime(&PlaytimeRequest {
                    games: Some(ids.to_vec()),
                    after: Some(serde_json::to_value(&after)?),
                    now: sent,
                    ..Default::default()
                })
                .await?;
            let on = !self.state().disposed && self.settings().streaming.sync_playtime;
            let Some(answer) = answer.filter(|_| on) else {
                return Ok(None);
            };
            // The host's clock against this PC's (taken half way through the request).
            let skew_ms = self.skew_of(answer.now.as_ref(), sent);
            let Some(theirs) = parse_wire_sessions(&answer.sessions, self.now(), skew_ms) else {
                self.log.debug(format!(
                    "ignored {}'s play sessions: not a valid list",
                    h.name
                ));
                return Ok(None);
            };
            *taken += self.take_sessions(h, theirs, to_local);
            let more = answer.more.as_ref().and_then(Value::as_bool) == Some(true);
            let next = parse_cursor(&answer.next);
            if next.is_some() && compare_cursors(next.as_ref(), after.as_ref()).is_gt() {
                after = next;
            } else if more {
                // No progress: stop here.
                return Ok(Some((after, false)));
            }
            if !more {
                return Ok(Some((after, true)));
            }
        }
        Ok(Some((after, false)))
    }

    /// The last played of this PC's store games the host does not offer (`relayed`: by id), sent to the host, and what
    /// its other PCs know of those games taken (it is asked about these games only: `want`): each of this PC's records
    /// gets a date that is a later play than its own (is_later_play: one within the tolerance is this PC's own date come
    /// back). Nothing is asked when this PC has no such game. False when the host does not sync play time (off there):
    /// nothing more to say to it.
    async fn exchange_recency(
        &self,
        h: &StoredHost,
        conn: &Arc<dyn HostConnection>,
        relayed: impl Fn(&str) -> bool + Send + Sync,
    ) -> anyhow::Result<bool> {
        let library = &self.deps.library;
        if !library.has(OptionalLibraryPart::SetSyncedLastPlayed) {
            return Ok(true);
        }
        let mine: Vec<Game> = library
            .games()
            .into_iter()
            .filter(|g| is_store_game_id(&g.id) && relayed(&g.id))
            .collect();
        if mine.is_empty() {
            return Ok(true);
        }
        let sent = self.now();
        let answer = conn
            .playtime(&PlaytimeRequest {
                recent: Some(to_values(own_recency(&mine, |_| true))?),
                want: Some(
                    mine.iter()
                        .take(MAX_RECENCY_WANTED)
                        .map(|g| g.id.clone())
                        .collect(),
                ),
                now: sent,
                ..Default::default()
            })
            .await?;
        let Some(answer) = answer else {
            return Ok(false);
        };
        let Some(recent) = answer.recent.as_ref().filter(|r| !r.is_null()) else {
            return Ok(true);
        };
        // The host's clock against this PC's (taken half way through the request).
        let skew_ms = self.skew_of(answer.now.as_ref(), sent);
        let Some(theirs) = parse_recency(recent, self.now(), skew_ms) else {
            self.log.debug(format!(
                "ignored {}'s last played dates: not a valid list",
                h.name
            ));
            return Ok(true);
        };
        let had: HashMap<&str, i64> = mine.iter().map(|g| (g.id.as_str(), played_at(g))).collect();
        let later: Vec<SyncedLastPlayed> = theirs
            .into_iter()
            .filter(|e| {
                had.get(e.game.as_str())
                    .is_some_and(|kept| is_later_play(e.at, *kept))
            })
            .map(|e| SyncedLastPlayed {
                id: e.game,
                at_ms: e.at,
            })
            .collect();
        let taken = library.set_synced_last_played(&later);
        if taken > 0 {
            self.log.info(format!(
                "Last played taken from {}: {}",
                h.name,
                counted(taken, "game")
            ));
        }
        Ok(true)
    }

    /// A host's sessions taken here, on the copy of each game that takes them; how many were new.
    fn take_sessions(
        &self,
        h: &StoredHost,
        theirs: Vec<WireSession>,
        to_local: &IndexMap<String, ToLocal>,
    ) -> usize {
        let add: Vec<SyncedSession> = theirs
            .into_iter()
            .filter_map(|s| {
                let to = to_local.get(&s.game)?;
                let copy = copy_for_store(&to.group.local, s.store.as_deref(), &to.pick);
                let game_id = copy.id.clone();
                Some(synced_session(s, game_id))
            })
            .collect();
        if add.is_empty() {
            return 0;
        }
        self.deps.library.add_synced_sessions(&add, &h.id)
    }
}

pub(super) fn library_has_sessions(library: &dyn StreamingLibrary) -> bool {
    library.has(OptionalLibraryPart::AllSessions)
        && library.has(OptionalLibraryPart::AddSyncedSessions)
}
