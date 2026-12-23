//! MetadataCloudService, first part (port of `src/main/metadata-cloud/service.ts`): the status, all.json and the
//! owner's pending writes, the configuration and the owner token.
use std::collections::HashSet;

use super::*;

impl Inner {
    pub(super) fn now(&self) -> i64 {
        (self.now)()
    }

    pub(super) fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    /// Call a listener; one that fails (TS: throws) is logged and does not stop the others.
    pub(super) fn call_listener(&self, call: impl FnOnce()) {
        if let Err(panic) = catch_panic(call) {
            let text = if let Some(text) = panic.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = panic.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic".to_string()
            };
            self.log.warn(format!(
                "metadata cloud: a recompilation listener failed ({text})"
            ));
        }
    }

    // --- status -----------------------------------------------------------------------------------

    pub(super) fn status(&self) -> MetadataCloudStatus {
        let config = self.config.snapshot();
        let (last_sync_at, generated_at, shared_relay_url) = self.cache.read(|c| {
            (
                c.last_sync_at.clone(),
                c.generated_at.clone(),
                c.relay_url.clone().unwrap_or_default(),
            )
        });
        let cloud_games = self.overlay.size();
        let mut library_games: i64 = 0;
        if cloud_games > 0 {
            let mut seen: HashSet<String> = HashSet::new();
            for game in self.library.games() {
                let Some(key) = game_metadata_key(&game) else {
                    continue;
                };
                if !key.is_empty() && self.overlay.has(&key) && !seen.contains(&key) {
                    seen.insert(key);
                    library_games += 1;
                }
            }
        }
        let has_token = config.token.is_some();
        let token_state = if has_token {
            config.token_state.unwrap_or(MetadataTokenState::Unchecked)
        } else {
            MetadataTokenState::None
        };
        let queued = self.queue.read(|q| q.items.len()) as i64;
        let now = self.now();
        let st = self.state.lock();
        let waiting = queued > 0 && now < st.flush_not_before;
        // An empty text counts as absent, as in TS (`config.tokenLogin ? ... : {}`).
        let filled =
            |text: &Option<String>| text.clone().filter(|text| has_token && !text.is_empty());
        MetadataCloudStatus {
            syncing: st.syncing.is_some(),
            last_sync_at,
            generated_at,
            last_error: st.last_error.clone(),
            cloud_games: cloud_games as i64,
            library_games,
            relay_url: config.relay_url.clone(),
            shared_relay_url,
            suggest_edits: config.suggest_edits,
            queued,
            queue_limit: if waiting { st.queue_limit } else { None },
            queue_next_at: if waiting {
                Some(iso(st.flush_not_before))
            } else {
                None
            },
            token: MetadataCloudStatusToken {
                state: token_state,
                login: filled(&config.token_login),
                checked_at: filled(&config.token_checked_at),
                error: filled(&config.token_error),
            },
            owner: token_state == MetadataTokenState::Ok,
        }
    }

    pub(super) fn emit_status(&self) {
        if self.disposed() {
            return;
        }
        self.events
            .emit(PlayOutEvent::MetadataCloudStatus(self.status()));
        let sends = self.sends_recomps();
        let listeners: Vec<PlainListener> = {
            let mut st = self.state.lock();
            let turned_on = sends && st.sent_recomps == Some(false);
            st.sent_recomps = Some(sends);
            if turned_on {
                st.sending_on.iter().map(|(_, l)| l.clone()).collect()
            } else {
                Vec::new()
            }
        };
        for listener in listeners {
            self.call_listener(|| listener());
        }
    }

    pub(super) fn notice(&self, kind: MetadataCloudNoticeKind, title: &str, message: String) {
        if self.disposed() {
            return;
        }
        self.events
            .emit(PlayOutEvent::MetadataCloudNotice(MetadataCloudNotice {
                kind,
                title: title.to_string(),
                message,
            }));
    }

    // --- all.json ---------------------------------------------------------------------------------

    /// Download all.json now (one download at a time); the next one is scheduled from its result.
    pub(super) fn sync(self: &Arc<Self>) -> SharedStatus {
        let run = {
            let mut st = self.state.lock();
            if let Some(syncing) = &st.syncing {
                return syncing.clone();
            }
            let this = self.clone();
            let run: SharedStatus = async move {
                match caught(this.download()).await {
                    Ok(()) => {
                        {
                            let mut st = this.state.lock();
                            st.last_error = None;
                            st.failures = 0;
                        }
                        // Owner writes all.json does not carry yet: look again soon.
                        let pending = this
                            .cache
                            .read(|c| c.pending.is_some() || c.pending_recomps.is_some());
                        this.schedule(if pending {
                            PENDING_RECHECK_MS
                        } else {
                            SYNC_INTERVAL_MS
                        });
                    }
                    Err(err) => {
                        let text = error_text(&err);
                        let failures = {
                            let mut st = this.state.lock();
                            st.last_error = Some(text.clone());
                            st.failures += 1;
                            st.failures
                        };
                        this.log
                            .warn(format!("metadata cloud: all.json download failed ({text})"));
                        let doubled = SYNC_RETRY_MS.saturating_mul(1_i64 << (failures - 1).min(20));
                        this.schedule(doubled.min(SYNC_INTERVAL_MS));
                    }
                }
                this.state.lock().syncing = None;
                this.emit_status();
                this.status()
            }
            .boxed()
            .shared();
            st.syncing = Some(run.clone());
            run
        };
        self.emit_status();
        // As in JS, the request is made before this returns: the download runs up to its first wait here, and goes
        // on as a task whether or not the caller waits for it.
        let _ = run.clone().now_or_never();
        tokio::spawn(run.clone().map(|_| ()));
        run
    }

    pub(super) fn schedule(self: &Arc<Self>, ms: i64) {
        let mut st = self.state.lock();
        if st.disposed {
            return;
        }
        if let Some(old) = st.sync_timer.take() {
            old.abort();
        }
        let weak = Arc::downgrade(self);
        st.sync_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            drop(inner.sync());
        }));
    }

    async fn download(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut headers: IndexMap<String, String> = IndexMap::new();
        headers.insert("User-Agent".to_string(), "PlayOut".to_string());
        headers.insert("Accept".to_string(), "application/json".to_string());
        // Only an ETag of a cache that holds something is worth a 304; and one an older PlayOut wrote (no `recomps`,
        // which it never read) is not sent, so the first download after an update brings PlayOut's list of
        // recompilations.
        let etag = self.cache.read(|c| match (&c.etag, &c.recomps) {
            (Some(etag), Some(recomps))
                if !etag.is_empty() && (!c.games.is_empty() || !recomps.is_empty()) =>
            {
                Some(etag.clone())
            }
            _ => None,
        });
        if let Some(etag) = etag {
            headers.insert("If-None-Match".to_string(), etag);
        }
        let unreachable = |err: &anyhow::Error| {
            anyhow::anyhow!(t(
                "mainMetadataCloud.cloudUnreachable",
                translate_vars! { "error" => error_text(err) },
            ))
        };
        let deadline = Instant::now() + Duration::from_millis(60_000);
        let fetching = (self.do_fetch)(FetchRequest {
            url: self.all_json_url.clone(),
            method: "GET".to_string(),
            headers,
            body: None,
        });
        let mut res = match within(deadline, fetching).await {
            Ok(res) => res,
            Err(err) => return Err(unreachable(&err)),
        };
        let at = iso(self.now());
        if res.status == 304 {
            self.cache.mutate(|c| c.last_sync_at = Some(at));
            self.settle_pending();
            self.settle_pending_recomps();
            self.apply_overlay();
            return Ok(());
        }
        let recomps_before = self.cloud_recomps();
        // Written while the download ran: kept.
        let kept = |cache: &JsonStore<CloudCacheFile>| {
            cache.read(|c| (c.pending.clone(), c.pending_recomps.clone()))
        };
        // 404: the repository has no all.json yet (it is new): an empty cloud, not an error. The owner's first writes
        // stay pending (the Action has not built all.json yet).
        if res.status == 404 {
            let (pending, pending_recomps) = kept(&self.cache);
            let mut next = empty_cache();
            next.recomps = Some(Vec::new());
            next.last_sync_at = Some(at);
            next.pending = pending;
            next.pending_recomps = pending_recomps;
            self.cache.mutate(|c| *c = next);
            self.settle_pending();
            self.settle_pending_recomps();
            self.apply_overlay();
            self.recomps_changed(&recomps_before);
            return Ok(());
        }
        if !res.ok() {
            anyhow::bail!(t(
                "mainMetadataCloud.cloudAnswered",
                translate_vars! { "status" => i64::from(res.status) },
            ));
        }
        let declared = js_number(res.header("content-length").unwrap_or("0"));
        if declared.is_some_and(|declared| declared > MAX_ALL_JSON_BYTES as f64) {
            anyhow::bail!("all.json is too large");
        }
        let text = match within(deadline, read_text_within(&mut res, MAX_ALL_JSON_BYTES)).await {
            Ok(text) => text,
            Err(err) => return Err(unreachable(&err)),
        };
        let Some(text) = text else {
            anyhow::bail!("all.json is too large");
        };
        let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
            .map_err(|_| anyhow::anyhow!("all.json is not valid JSON"))?;
        let Value::Object(mut file) = raw else {
            anyhow::bail!("all.json has an unexpected form");
        };
        let games: IndexMap<String, Value> = match file.remove("games") {
            Some(Value::Object(games)) => games.into_iter().collect(),
            _ => IndexMap::new(),
        };
        // An unusable relay URL (normalize_relay_url gives None) is as none.
        let relay = file
            .get("relayUrl")
            .and_then(Value::as_str)
            .and_then(normalize_relay_url)
            .unwrap_or_default();
        let relay_before = self.cache.read(|c| c.relay_url.clone().unwrap_or_default());
        let generated_at = file
            .get("generatedAt")
            .and_then(Value::as_str)
            .map(|text| utf16_prefix(text, 64));
        let (pending, pending_recomps) = kept(&self.cache);
        let mut next = empty_cache();
        next.etag = res.header("etag").map(str::to_string);
        next.last_sync_at = Some(at);
        next.generated_at = generated_at;
        next.relay_url = Some(relay.clone()).filter(|relay| !relay.is_empty());
        next.games = games;
        // Always written (an all.json without the key, from before recompilations were listed, has none).
        next.recomps = Some(parse_cloud_recomps(
            file.get("recomps").unwrap_or(&Value::Null),
        ));
        next.pending = pending;
        next.pending_recomps = pending_recomps;
        self.cache.mutate(|c| *c = next);
        self.settle_pending();
        self.settle_pending_recomps();
        self.apply_overlay();
        self.recomps_changed(&recomps_before);
        // The repository announced a relay: what waits for one can go now.
        if !relay.is_empty() && relay != relay_before && self.has_queued() {
            Self::start_flush(&self.flush_queue(true));
        }
        Ok(())
    }

    /// The overlay: the cached all.json with the owner's pending writes laid over it.
    pub(super) fn apply_overlay(&self) {
        let cache = self.cache.snapshot();
        let mut pending: IndexMap<String, Value> = IndexMap::new();
        for (key, p) in cache.pending.iter().flatten() {
            pending.insert(
                key.clone(),
                serde_json::to_value(&p.fields).unwrap_or(Value::Null),
            );
        }
        // `{ ...cache.games, [key]: p.fields }`: a pending write takes its game's place, a new key comes last.
        let games = cache
            .games
            .iter()
            .map(|(key, fields)| (key, pending.get(key).unwrap_or(fields)))
            .chain(
                pending
                    .iter()
                    .filter(|(key, _)| !cache.games.contains_key(*key)),
            );
        self.overlay.replace_all(games);
    }

    /// After a download: a pending owner write the downloaded all.json carries is done (and the owner's local edit
    /// that says the same is tidied away); one an all.json built well after it does not carry was replaced since; one
    /// older than PENDING_MAX_MS is given up. The rest stays pending.
    ///
    /// PORT-NOTE: TS passed the downloaded games and their generatedAt in; both are what the cache holds at every
    /// call, so they are read from it here (no copy of the whole cloud).
    fn settle_pending(&self) {
        let now = self.now();
        let outcome = self.cache.read(|c| {
            let pending = c.pending.as_ref()?;
            let built = c
                .generated_at
                .as_deref()
                .filter(|text| !text.is_empty())
                .and_then(date_parse_ms);
            let mut keep: IndexMap<String, PendingWrite> = IndexMap::new();
            let mut confirmed: Vec<(String, MetadataEdit)> = Vec::new();
            for (key, p) in pending {
                let at = date_parse_ms(&p.at);
                let there = c.games.get(key).and_then(safe_parse_metadata_edit);
                if carries(there.as_ref(), &p.fields) {
                    confirmed.push((key.clone(), p.fields.clone()));
                    continue;
                }
                if let (Some(built), Some(at)) = (built, at) {
                    if built > at + PENDING_BUILD_MARGIN_MS {
                        continue;
                    }
                }
                match at {
                    Some(at) if now - at <= PENDING_MAX_MS => {}
                    _ => continue,
                }
                keep.insert(key.clone(), p.clone());
            }
            if keep.len() == pending.len() {
                return None;
            }
            Some((keep, confirmed))
        });
        let Some((keep, confirmed)) = outcome else {
            return;
        };
        self.cache.mutate(|c| {
            c.pending = if keep.is_empty() { None } else { Some(keep) };
        });
        for (key, fields) in confirmed {
            self.tidy_local_edit(&key, &fields);
        }
    }

    /// An owner write shows at once and stays laid over all.json until a download carries it (settle_pending);
    /// all.json is checked again after PENDING_RECHECK_MS.
    pub(super) fn add_pending(self: &Arc<Self>, key: &str, fields: &MetadataEdit) {
        let write = PendingWrite {
            fields: fields.clone(),
            at: iso(self.now()),
        };
        self.cache.mutate(|c| {
            c.pending
                .get_or_insert_with(IndexMap::new)
                .insert(key.to_string(), write);
        });
        let value = serde_json::to_value(fields).unwrap_or(Value::Null);
        self.overlay.set(key, Some(&value));
        let syncing = self.state.lock().syncing.is_some();
        if !syncing {
            self.schedule(PENDING_RECHECK_MS);
        }
    }

    /// The owner's own local edit of fields the cloud now carries with the same value is removed: the cloud has it,
    /// and later approvals of that field must not hide behind it. Only once a downloaded all.json carries the write
    /// (settle_pending): until then the local edit keeps showing it.
    fn tidy_local_edit(&self, key: &str, fields: &MetadataEdit) {
        for game in self.library.games() {
            if game_metadata_key(&game).as_deref() != Some(key) {
                continue;
            }
            let local = local_metadata_edit(&game);
            let same: Vec<MetadataEditField> = METADATA_EDIT_FIELDS
                .iter()
                .copied()
                .filter(|f| {
                    local.has(*f)
                        && fields.has(*f)
                        && same_metadata_value(local.value(*f).as_ref(), fields.value(*f).as_ref())
                })
                .collect();
            if same.is_empty() {
                continue;
            }
            if let Err(err) = self.library.clear_metadata_edit(&game.id, Some(&same)) {
                self.log.warn(format!(
                    "metadata cloud: could not tidy {}'s edit ({})",
                    game.id,
                    error_text(&err)
                ));
            }
        }
        // The owner's edits of host-only games (remote-metadata-edits.json) too.
        if let Err(err) = self.library.tidy_remote_metadata_edit(key, fields) {
            self.log.warn(format!(
                "metadata cloud: could not tidy the host games' edit of {key} ({})",
                error_text(&err)
            ));
        }
    }

    // --- configuration and the owner token --------------------------------------------------------

    fn crypto(&self) -> Arc<dyn TokenCrypto> {
        self.state
            .lock()
            .crypto_api
            .get_or_insert_with(electron_crypto)
            .clone()
    }

    /// The owner token, decrypted once; None when there is none or it cannot be read on this PC.
    pub(super) fn owner_token(&self) -> Option<String> {
        if let Some(token) = self.state.lock().token.clone() {
            return token;
        }
        let token = match self.config.read(|c| c.token.clone()) {
            None => None,
            Some(saved) => match saved.plain.filter(|plain| !plain.is_empty()) {
                Some(plain) => Some(plain),
                None => {
                    let blob = decode_base64(saved.encrypted.as_deref().unwrap_or(""));
                    match self.crypto().decrypt_string(&blob) {
                        Ok(token) => Some(token),
                        Err(err) => {
                            self.log.warn(format!(
                                "metadata cloud: the saved token could not be decrypted ({})",
                                error_text(&err)
                            ));
                            None
                        }
                    }
                }
            },
        };
        self.state.lock().token = Some(token.clone());
        token
    }

    pub(super) async fn set_config(
        self: &Arc<Self>,
        patch: MetadataCloudConfigPatch,
    ) -> anyhow::Result<MetadataCloudStatus> {
        let mut flush = false;
        if let Some(relay_url) = &patch.relay_url {
            let Some(relay) = normalize_relay_url(relay_url) else {
                anyhow::bail!(t_main("mainMetadataCloud.relayHttps", None));
            };
            if relay != self.config.read(|c| c.relay_url.clone()) {
                flush = !relay.is_empty();
            }
            self.config.mutate(|c| c.relay_url = relay);
        }
        if let Some(suggest_edits) = patch.suggest_edits {
            self.config.mutate(|c| c.suggest_edits = suggest_edits);
            flush = flush || suggest_edits;
        }
        let mut check = false;
        if let Some(token) = &patch.token {
            let token = js_trim(token.as_deref().unwrap_or("")).to_string();
            if token.is_empty() {
                self.state.lock().token = Some(None);
                self.config.mutate(|c| {
                    c.token = None;
                    c.token_state = None;
                    c.token_login = None;
                    c.token_checked_at = None;
                    c.token_error = None;
                });
            } else {
                if token.encode_utf16().count() > 400 || token.chars().any(is_js_whitespace) {
                    anyhow::bail!(t_main("mainMetadataCloud.notToken", None));
                }
                let crypto = self.crypto();
                let stored = if crypto.is_encryption_available() {
                    CloudConfigToken {
                        encrypted: Some(STANDARD.encode(crypto.encrypt_string(&token)?)),
                        plain: None,
                    }
                } else {
                    CloudConfigToken {
                        encrypted: None,
                        plain: Some(token.clone()),
                    }
                };
                if stored.encrypted.as_deref().unwrap_or("").is_empty() {
                    self.log.warn(
                        "safeStorage encryption is not available; the metadata token is kept as plain JSON",
                    );
                }
                self.state.lock().token = Some(Some(token));
                self.config.mutate(|c| {
                    c.token = Some(stored);
                    c.token_state = Some(MetadataTokenState::Unchecked);
                    c.token_login = None;
                    c.token_checked_at = None;
                    c.token_error = None;
                });
                check = true;
            }
        }
        if check {
            self.check_token().await;
        }
        self.emit_status();
        let flushing = flush.then(|| self.flush_queue(true));
        // As in TS, the status is the one before the flush sends anything.
        let status = self.status();
        if let Some(flushing) = &flushing {
            Self::start_flush(flushing);
        }
        Ok(status)
    }

    /// Ask GitHub whether the token works and may write to the metadata repository.
    pub(super) async fn check_token(self: &Arc<Self>) -> MetadataCloudStatus {
        let Some(token) = self.owner_token().filter(|token| !token.is_empty()) else {
            if self.config.read(|c| c.token.is_some()) {
                self.config.mutate(|c| {
                    c.token_state = Some(MetadataTokenState::Invalid);
                    c.token_error = Some(t_main("mainMetadataCloud.tokenUnreadable", None));
                });
            }
            self.emit_status();
            return self.status();
        };
        let at = iso(self.now());
        let repo =
            || translate_vars! { "owner" => METADATA_REPO.owner, "repo" => METADATA_REPO.repo };
        match self.client(&token).check_access().await {
            Ok(access) => {
                self.config.mutate(|c| {
                    c.token_state = Some(if access.can_write {
                        MetadataTokenState::Ok
                    } else {
                        MetadataTokenState::NoAccess
                    });
                    c.token_login = Some(access.login).filter(|login| !login.is_empty());
                    c.token_checked_at = Some(at);
                    c.token_error = if access.can_write {
                        None
                    } else {
                        Some(t("mainMetadataCloud.tokenCannotWrite", repo()))
                    };
                });
            }
            Err(err) => {
                let status = github_status(&err);
                self.config.mutate(|c| {
                    c.token_checked_at = Some(at);
                    if status == 401 {
                        c.token_state = Some(MetadataTokenState::Invalid);
                        c.token_error = Some(t_main("mainMetadataCloud.tokenRefused", None));
                    } else if status == 403 || status == 404 {
                        c.token_state = Some(MetadataTokenState::NoAccess);
                        c.token_error = Some(t("mainMetadataCloud.tokenNoAccess", repo()));
                    } else {
                        c.token_state = Some(MetadataTokenState::Unchecked);
                        c.token_error = Some(error_text(&err));
                    }
                });
            }
        }
        self.emit_status();
        let ok = self
            .config
            .read(|c| c.token_state == Some(MetadataTokenState::Ok));
        let flushing = (ok && self.has_queued()).then(|| self.flush_queue(true));
        // As in TS, the status is the one before the flush sends anything.
        let status = self.status();
        if let Some(flushing) = &flushing {
            Self::start_flush(flushing);
        }
        status
    }

    pub(super) fn client(&self, token: &str) -> GitHubClient {
        GitHubClient::new(GitHubClientOptions {
            token: token.to_string(),
            fetch: Some(self.do_fetch.clone()),
            ..Default::default()
        })
    }

    /// The owner's client; an error when this PC has no working owner token.
    pub(super) fn owner_client(&self) -> anyhow::Result<GitHubClient> {
        let token = self.owner_token().filter(|token| !token.is_empty());
        let ok = self
            .config
            .read(|c| c.token_state == Some(MetadataTokenState::Ok));
        match token {
            Some(token) if ok => Ok(self.client(&token)),
            _ => anyhow::bail!(t_main("mainMetadataCloud.addTokenFirst", None)),
        }
    }

    /// Whether edits are published (a saved token that is not known to be bad) rather than suggested.
    pub(super) fn is_owner(&self) -> bool {
        self.config.read(|c| {
            c.token.is_some()
                && matches!(
                    c.token_state,
                    Some(MetadataTokenState::Ok) | Some(MetadataTokenState::Unchecked)
                )
        })
    }

    /// `config.suggestEdits`.
    pub(super) fn suggest_edits(&self) -> bool {
        self.config.read(|c| c.suggest_edits)
    }

    /// The relay this PC uses: its own setting, else the one the repository announces.
    pub(super) fn relay_url(&self) -> String {
        let own = self.config.read(|c| c.relay_url.clone());
        if !own.is_empty() {
            return own;
        }
        self.cache.read(|c| c.relay_url.clone().unwrap_or_default())
    }

    /// Owner: write the relay URL to the repository's config.json, so every PlayOut learns it with all.json.
    pub(super) async fn share_relay_url(&self) -> anyhow::Result<()> {
        let relay = self.config.read(|c| c.relay_url.clone());
        if relay.is_empty() {
            anyhow::bail!(t_main("mainMetadataCloud.enterRelay", None));
        }
        let gh = self.owner_client()?;
        let current = gh.read_file("config.json", METADATA_REPO.branch).await?;
        // A file that is not a JSON object is replaced.
        let mut record: Map<String, Value> = match &current {
            Some(current) => match serde_json::from_str::<Value>(&current.text) {
                Ok(Value::Object(record)) => record,
                _ => Map::new(),
            },
            None => Map::new(),
        };
        if record.get("relayUrl").and_then(Value::as_str) == Some(relay.as_str()) {
            return Ok(());
        }
        record.insert("relayUrl".to_string(), Value::String(relay));
        gh.write_file(WriteFileOptions {
            path: "config.json".to_string(),
            branch: METADATA_REPO.branch.to_string(),
            text: format!(
                "{}\n",
                serde_json::to_string_pretty(&Value::Object(record))?
            ),
            message: "Relay URL".to_string(),
            sha: current.map(|current| current.sha),
        })
        .await
    }
}
